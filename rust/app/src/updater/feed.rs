//! 签名更新清单（`update.json`）解析、Ed25519 验签与 GitHub API 兜底。
//!
//! 信任边界（与 abdm-rs 一致）：
//! - 优先读取 `releases/latest/download/update.json`，用内置公钥验证
//!   `signed.sums` / `signed.sig` 后再信任其中的版本号、下载地址与 SHA-256；
//! - 仅当清单不可用（网络错误 / 404 等非 2xx）时才回退到 GitHub API，
//!   且回退路径仍必须下载并验证 `SHA256SUMS` + `SHA256SUMS.sig`；
//! - 验签或校验失败属于安全错误，直接中止检查，绝不静默降级到无签名路径。

use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::Deserialize;

use super::types::{UpdateInfo, is_newer_version, parse_version};

/// 托管 Release 的 GitHub 仓库。
pub const GITHUB_REPO: &str = "ID-VerNe/PyClipboardHistory";
/// 与版本号、`SHA256SUMS` 一起签名的上下文前缀。
pub const SIGNING_CONTEXT: &str = "PyClipboardHistory release ";

/// 与仓库 secret `UPDATE_SIGNING_KEY` 匹配的内置 Ed25519 公钥。
/// 轮换密钥时需同时更新发布工作流 secret 与本常量。
pub const EMBEDDED_PUBLIC_KEY_B64: &str = "d0U+NK0wQqO7mlEV4H5bWMMZvn+zsd2m8WfbUKv+ETY=";

/// 单个请求读取上限（清单与 SHA256SUMS 都很小，防止异常响应耗尽内存）。
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// 更新发现所需的 URL，测试可替换为本地 mock 服务。
#[derive(Debug, Clone)]
pub struct UpdateEndpoints {
    pub manifest_url: String,
    pub api_url: String,
    pub releases_page: String,
}

impl Default for UpdateEndpoints {
    fn default() -> Self {
        Self {
            manifest_url: format!(
                "https://github.com/{GITHUB_REPO}/releases/latest/download/update.json"
            ),
            api_url: format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest"),
            releases_page: format!("https://github.com/{GITHUB_REPO}/releases"),
        }
    }
}

impl UpdateEndpoints {
    /// 基于 GitHub 基址（如本地 mock `http://127.0.0.1:port`）构造端点，路径与生产一致。
    pub fn from_base(base: &str) -> Self {
        let base = base.trim_end_matches('/');
        Self {
            manifest_url: format!("{base}/{GITHUB_REPO}/releases/latest/download/update.json"),
            api_url: format!("{base}/repos/{GITHUB_REPO}/releases/latest"),
            releases_page: format!("{base}/{GITHUB_REPO}/releases"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct UpdateManifest {
    version: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    installer: Option<ManifestAsset>,
    #[serde(default)]
    signed: Option<SignedBlock>,
}

#[derive(Debug, Deserialize)]
struct ManifestAsset {
    name: String,
    url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct SignedBlock {
    sums: String,
    sig: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GithubRelease {
    pub(super) tag_name: String,
    #[serde(default)]
    pub(super) html_url: Option<String>,
    #[serde(default)]
    pub(super) body: String,
    #[serde(default)]
    pub(super) assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct GithubAsset {
    pub(super) name: String,
    pub(super) browser_download_url: String,
    #[serde(default)]
    pub(super) size: u64,
}

enum FeedError {
    Unavailable(String),
    Security(String),
}

/// 解码内置的 Ed25519 公钥。
pub fn embedded_public_key() -> Result<[u8; 32], String> {
    decode_public_key(EMBEDDED_PUBLIC_KEY_B64)
}

fn decode_public_key(b64: &str) -> Result<[u8; 32], String> {
    let bytes = BASE64
        .decode(b64.trim())
        .map_err(|err| format!("内置更新公钥不是合法 Base64: {err}"))?;
    bytes
        .try_into()
        .map_err(|_| "内置更新公钥必须为 32 字节".to_owned())
}

/// 验证对 `"PyClipboardHistory release {version}\n{sums}"` 的 Ed25519 签名。
pub fn verify_signed_sums(
    version: &str,
    sums: &str,
    signature_b64: &str,
    public_key: &[u8; 32],
) -> Result<(), String> {
    let signature_bytes = BASE64
        .decode(signature_b64.trim())
        .map_err(|err| format!("SHA256SUMS 签名不是合法 Base64: {err}"))?;
    let signature = Signature::from_slice(&signature_bytes)
        .map_err(|err| format!("Ed25519 签名长度非法: {err}"))?;
    let key =
        VerifyingKey::from_bytes(public_key).map_err(|err| format!("Ed25519 公钥非法: {err}"))?;
    let message = format!("{SIGNING_CONTEXT}{version}\n{sums}");
    key.verify(message.as_bytes(), &signature)
        .map_err(|_| "更新签名验证失败".to_owned())
}

/// 解析 `SHA256SUMS`（每行 `<64 位十六进制>  <文件名>`）为文件名 → 小写哈希映射。
pub fn parse_sha256sums(sums: &str) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    for (index, raw_line) in sums.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("SHA256SUMS 第 {} 行格式非法", index + 1));
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("SHA256SUMS 第 {} 行的 SHA-256 非法", index + 1));
        }
        let name = name.trim_start_matches('*');
        if name.is_empty() {
            return Err(format!("SHA256SUMS 第 {} 行缺少文件名", index + 1));
        }
        map.insert(name.to_owned(), hash.to_ascii_lowercase());
    }
    if map.is_empty() {
        return Err("SHA256SUMS 为空".to_owned());
    }
    Ok(map)
}

/// 将更新资源文件名限制为安全的单个路径片段。
pub(super) fn sanitize_asset_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.len() >= 5 && trimmed.to_ascii_lowercase().ends_with(".exe") {
        trimmed.to_owned()
    } else {
        "PyClipboardHistory-setup.exe".to_owned()
    }
}

/// 评估已签名的 `update.json`：仅在版本更新时返回 [`UpdateInfo`]。
pub fn evaluate_update_manifest(
    json: &str,
    current: &str,
    public_key: &[u8; 32],
) -> Result<Option<UpdateInfo>, String> {
    let manifest: UpdateManifest =
        serde_json::from_str(json).map_err(|err| format!("解析 update.json 失败: {err}"))?;
    let version = manifest
        .version
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();
    if version.is_empty() || parse_version(&version).is_none() {
        return Err("update.json 缺少合法的版本号".to_owned());
    }
    if !is_newer_version(&version, current) {
        return Ok(None);
    }
    let signed = manifest
        .signed
        .ok_or_else(|| "update.json 缺少 signed 校验块".to_owned())?;
    verify_signed_sums(&version, &signed.sums, &signed.sig, public_key)?;
    let sums = parse_sha256sums(&signed.sums)?;

    let (download_url, asset_name, asset_size, sha256) = match manifest.installer {
        None => (None, None, None, None),
        Some(asset) => {
            let name = asset.name.trim().to_owned();
            let url = asset.url.trim().to_owned();
            if name.is_empty() || url.is_empty() {
                return Err("update.json 的 installer 条目不完整".to_owned());
            }
            let hash = sums
                .get(&name)
                .cloned()
                .ok_or_else(|| format!("installer 资源 {name} 未出现在已签名的 SHA256SUMS 中"))?;
            if !asset.sha256.trim().is_empty() && !asset.sha256.trim().eq_ignore_ascii_case(&hash) {
                return Err("update.json 的 installer sha256 与已签名 SHA256SUMS 不一致".to_owned());
            }
            (
                Some(url),
                Some(sanitize_asset_name(&name)),
                (asset.size > 0).then_some(asset.size),
                Some(hash),
            )
        }
    };
    let html_url = resolve_release_url(Some(&manifest.html_url), &version);
    Ok(Some(UpdateInfo {
        version,
        html_url,
        download_url,
        asset_name,
        asset_size,
        sha256,
        notes: manifest.notes,
    }))
}

/// 从 GitHub “latest release” API 原始 JSON 提取更新信息（此时尚无校验和）。
#[cfg(test)]
pub fn evaluate_latest_release(json: &str, current: &str) -> Result<Option<UpdateInfo>, String> {
    let release: GithubRelease = serde_json::from_str(json)
        .map_err(|err| format!("解析 GitHub Release JSON 失败: {err}"))?;
    Ok(evaluate_release(release, current))
}

/// 从已解析的 GitHub Release 评估更新；选择 Inno Setup 安装包资源。
pub(super) fn evaluate_release(release: GithubRelease, current: &str) -> Option<UpdateInfo> {
    let tag = release.tag_name.trim().to_owned();
    if tag.is_empty() || !is_newer_version(&tag, current) {
        return None;
    }
    let version = tag.trim_start_matches(['v', 'V']).to_owned();
    let asset = select_installer_asset(&release.assets);
    let html_url = resolve_release_url(release.html_url.as_deref(), &version);
    Some(UpdateInfo {
        version,
        html_url,
        download_url: asset.map(|a| a.browser_download_url.clone()),
        asset_name: asset.map(|a| sanitize_asset_name(&a.name)),
        asset_size: asset.and_then(|a| (a.size > 0).then_some(a.size)),
        sha256: None,
        notes: release.body,
    })
}

/// 严格校验发布页 URL：仅允许本仓库的 `https://github.com/<GITHUB_REPO>/releases/...`，
/// 且禁止 ASCII 控制字符、空白字符、反斜杠、`@` userinfo 与 `..` 路径穿越段。
pub fn is_allowed_release_url(url: &str) -> bool {
    if url.is_empty()
        || url
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace() || matches!(c, '\\' | '@'))
    {
        return false;
    }
    let releases_page = UpdateEndpoints::default().releases_page;
    if url == releases_page {
        return true;
    }
    let prefix = format!("{releases_page}/");
    let Some(rest) = url.strip_prefix(&prefix) else {
        return false;
    };
    !rest.is_empty() && !rest.split(['/', '?', '#']).any(|segment| segment == "..")
}

/// 选用通过校验的发布页 URL，否则回退到基于版本号构造的规范 GitHub Release 地址。
fn resolve_release_url(candidate: Option<&str>, version: &str) -> String {
    if let Some(trimmed) = candidate.map(str::trim)
        && is_allowed_release_url(trimmed)
    {
        return trimmed.to_owned();
    }
    let releases_page = UpdateEndpoints::default().releases_page;
    let canonical = format!("{releases_page}/tag/v{version}");
    if is_allowed_release_url(&canonical) {
        canonical
    } else {
        releases_page
    }
}

/// 选择 Inno Setup 安装包（文件名同时包含 `setup` 且以 `.exe` 结尾）。
pub(super) fn select_installer_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    assets.iter().find(|asset| {
        let lower = asset.name.to_ascii_lowercase();
        lower.ends_with(".exe") && lower.contains("setup")
    })
}

fn find_asset<'a>(assets: &'a [GithubAsset], name: &str) -> Option<&'a GithubAsset> {
    assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case(name))
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(20))
        .user_agent(&format!(
            "PyClipboardHistory-updater/{}",
            super::current_version()
        ))
        .build()
}

/// 发起 GET 请求并读取文本响应；HTTP 错误状态也会返回状态码以便区分 404 与网络错误。
fn get_text(agent: &ureq::Agent, url: &str, accept: &str) -> Result<(u16, String), String> {
    let response = match agent.get(url).set("Accept", accept).call() {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) => return Ok((code, String::new())),
        Err(ureq::Error::Transport(err)) => {
            return Err(format!("请求 {url} 失败: {err}"));
        }
    };
    let status = response.status();
    let mut body = String::new();
    response
        .into_reader()
        .take(MAX_BODY_BYTES)
        .read_to_string(&mut body)
        .map_err(|err| format!("读取 {url} 响应失败: {err}"))?;
    Ok((status, body))
}

fn fetch_from_manifest(
    agent: &ureq::Agent,
    endpoints: &UpdateEndpoints,
    public_key: &[u8; 32],
    current: &str,
) -> Result<Option<UpdateInfo>, FeedError> {
    let (status, body) = get_text(agent, &endpoints.manifest_url, "application/json")
        .map_err(FeedError::Unavailable)?;
    if !(200..300).contains(&status) {
        return Err(FeedError::Unavailable(format!(
            "update.json 返回 HTTP {status}"
        )));
    }
    evaluate_update_manifest(&body, current, public_key).map_err(FeedError::Security)
}

fn fetch_from_github_api(
    agent: &ureq::Agent,
    endpoints: &UpdateEndpoints,
    public_key: &[u8; 32],
    current: &str,
) -> Result<Option<UpdateInfo>, String> {
    let (status, body) = get_text(agent, &endpoints.api_url, "application/vnd.github+json")?;
    if !(200..300).contains(&status) {
        return Err(format!("GitHub API 返回 HTTP {status}"));
    }
    let release: GithubRelease = serde_json::from_str(&body)
        .map_err(|err| format!("解析 GitHub Release JSON 失败: {err}"))?;
    let Some(mut info) = evaluate_release(release.clone(), current) else {
        return Ok(None);
    };
    let Some(asset_name) = info.asset_name.clone() else {
        return Err("最新 Release 中没有可用的安装包（*setup.exe）".to_owned());
    };
    let sums_asset = find_asset(&release.assets, "SHA256SUMS")
        .ok_or_else(|| "Release 缺少 SHA256SUMS".to_owned())?;
    let sig_asset = find_asset(&release.assets, "SHA256SUMS.sig")
        .ok_or_else(|| "Release 缺少 SHA256SUMS.sig".to_owned())?;
    let (sums_status, sums) = get_text(agent, &sums_asset.browser_download_url, "*/*")?;
    if !(200..300).contains(&sums_status) {
        return Err(format!("下载 SHA256SUMS 返回 HTTP {sums_status}"));
    }
    let (sig_status, sig) = get_text(agent, &sig_asset.browser_download_url, "*/*")?;
    if !(200..300).contains(&sig_status) {
        return Err(format!("下载 SHA256SUMS.sig 返回 HTTP {sig_status}"));
    }
    verify_signed_sums(&info.version, &sums, sig.trim(), public_key)?;
    let hashes = parse_sha256sums(&sums)?;
    let hash = hashes
        .get(&asset_name)
        .cloned()
        .ok_or_else(|| format!("{asset_name} 未出现在已签名的 SHA256SUMS 中"))?;
    info.sha256 = Some(hash);
    Ok(Some(info))
}

/// 检查更新：优先签名清单，仅在清单不可用时回退 GitHub API。
pub(super) fn fetch_update(
    endpoints: &UpdateEndpoints,
    public_key: &[u8; 32],
    current: &str,
) -> Result<Option<UpdateInfo>, String> {
    let agent = http_agent();
    match fetch_from_manifest(&agent, endpoints, public_key, current) {
        Ok(info) => Ok(info),
        Err(FeedError::Security(err)) => Err(err),
        Err(FeedError::Unavailable(manifest_err)) => {
            fetch_from_github_api(&agent, endpoints, public_key, current)
                .map_err(|api_err| format!("{manifest_err}；GitHub API 兜底：{api_err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUBLIC_KEY_B64: &str = "45rnuo+MkUe8q7Q8vezB6HYyWNm5wPcYnyBIMcCHh+Q=";
    const TEST_VERSION: &str = "2026.1225.120000";
    const TEST_SUMS: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  PyClipboardHistory-2026.1225.120000-setup.exe\nbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  PyClipboardHistory-2026.1225.120000-portable-x64.zip\n";
    const TEST_SIG: &str =
        "b+TMP0lfCDMAiMyUpE1+5jkOzSELWmpUdCVS0MMNNi/q4Gn/MeEg6IjCZCPdneLZ3L+A6B12X0ZVRXU8PGr9Bg==";

    fn test_key() -> [u8; 32] {
        decode_public_key(TEST_PUBLIC_KEY_B64).expect("测试公钥应可解码")
    }

    fn manifest_json() -> String {
        serde_json::json!({
            "schema": 1,
            "version": TEST_VERSION,
            "tag": format!("v{TEST_VERSION}"),
            "html_url": format!("https://github.com/{GITHUB_REPO}/releases/tag/v{TEST_VERSION}"),
            "notes": "## Changes\n\n- test",
            "installer": {
                "name": format!("PyClipboardHistory-{TEST_VERSION}-setup.exe"),
                "size": 1234,
                "sha256": "a".repeat(64),
                "url": format!("https://example.invalid/PyClipboardHistory-{TEST_VERSION}-setup.exe"),
            },
            "signed": { "sums": TEST_SUMS, "sig": TEST_SIG },
        })
        .to_string()
    }

    #[test]
    fn embedded_public_key_decodes() {
        assert_eq!(embedded_public_key().expect("内置公钥应可解码").len(), 32);
    }

    #[test]
    fn verifies_signed_sums_and_rejects_tampering() {
        let key = test_key();
        verify_signed_sums(TEST_VERSION, TEST_SUMS, TEST_SIG, &key).expect("夹具签名应通过");
        let tampered = TEST_SUMS.replace('a', "c");
        assert!(verify_signed_sums(TEST_VERSION, &tampered, TEST_SIG, &key).is_err());
        assert!(verify_signed_sums("2026.1225.120001", TEST_SUMS, TEST_SIG, &key).is_err());
    }

    #[test]
    fn evaluates_signed_manifest_for_newer_version() {
        let info = evaluate_update_manifest(&manifest_json(), "2026.1225.110000", &test_key())
            .expect("签名清单应可解析")
            .expect("应发现新版本");
        assert_eq!(info.version, TEST_VERSION);
        assert_eq!(info.asset_size, Some(1234));
        assert_eq!(info.sha256.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(
            info.asset_name.as_deref(),
            Some(format!("PyClipboardHistory-{TEST_VERSION}-setup.exe").as_str())
        );
        assert!(info.download_url.is_some());
    }

    #[test]
    fn manifest_with_legacy_exe_field_has_no_installer() {
        let mut value: serde_json::Value = serde_json::from_str(&manifest_json()).unwrap();
        let object = value.as_object_mut().unwrap();
        let installer = object.remove("installer").unwrap();
        object.insert("exe".to_owned(), installer);
        let info = evaluate_update_manifest(&value.to_string(), "2026.1225.110000", &test_key())
            .expect("旧清单应可解析但不应给出安装器")
            .expect("仍应发现新版本");
        assert!(info.download_url.is_none());
        assert!(info.asset_name.is_none());
    }

    #[test]
    fn ignores_manifest_not_newer_than_current() {
        let key = test_key();
        assert_eq!(
            evaluate_update_manifest(&manifest_json(), TEST_VERSION, &key).expect("同版本不报错"),
            None
        );
        assert_eq!(
            evaluate_update_manifest(&manifest_json(), "2026.1225.130000", &key)
                .expect("旧版本不报错"),
            None
        );
    }

    #[test]
    fn rejects_tampered_manifest_sums() {
        let json = manifest_json().replace(&"a".repeat(64), &"c".repeat(64));
        let err = evaluate_update_manifest(&json, "2026.1225.110000", &test_key())
            .expect_err("篡改后的清单必须验签失败");
        assert!(err.contains("签名"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_manifest_without_signed_block() {
        let mut value: serde_json::Value = serde_json::from_str(&manifest_json()).unwrap();
        value.as_object_mut().unwrap().remove("signed");
        let err = evaluate_update_manifest(&value.to_string(), "2026.1225.110000", &test_key())
            .expect_err("缺少 signed 块必须报错");
        assert!(err.contains("signed"), "unexpected error: {err}");
    }

    #[test]
    fn parses_sha256sums_and_rejects_malformed_lines() {
        let map = parse_sha256sums(TEST_SUMS).expect("合法 SHA256SUMS");
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get(&format!("PyClipboardHistory-{TEST_VERSION}-setup.exe")),
            Some(&"a".repeat(64))
        );
        assert!(parse_sha256sums("zzzz  file.exe\n").is_err());
        assert!(parse_sha256sums("").is_err());
    }

    #[test]
    fn api_release_picks_setup_installer_asset() {
        let json = serde_json::json!({
            "tag_name": format!("v{TEST_VERSION}"),
            "html_url": format!("https://github.com/{GITHUB_REPO}/releases/tag/v{TEST_VERSION}"),
            "body": "notes",
            "assets": [
                { "name": format!("PyClipboardHistory-{TEST_VERSION}-portable-x64.zip"), "browser_download_url": "https://example.invalid/portable.zip", "size": 99 },
                { "name": format!("PyClipboardHistory-{TEST_VERSION}-x64.exe"), "browser_download_url": "https://example.invalid/app.exe", "size": 42 },
                { "name": format!("PyClipboardHistory-{TEST_VERSION}-setup.exe"), "browser_download_url": "https://example.invalid/setup.exe", "size": 77 }
            ]
        })
        .to_string();
        let info = evaluate_latest_release(&json, "2026.1225.110000")
            .expect("API JSON 应可解析")
            .expect("应发现新版本");
        assert_eq!(
            info.asset_name.as_deref(),
            Some(format!("PyClipboardHistory-{TEST_VERSION}-setup.exe").as_str())
        );
        assert_eq!(
            info.download_url.as_deref(),
            Some("https://example.invalid/setup.exe")
        );
        assert_eq!(info.asset_size, Some(77));
        assert!(info.sha256.is_none());
        assert_eq!(evaluate_latest_release(&json, TEST_VERSION).unwrap(), None);
    }

    #[test]
    fn api_release_without_setup_asset_has_no_download() {
        let json = serde_json::json!({
            "tag_name": format!("v{TEST_VERSION}"),
            "html_url": format!("https://github.com/{GITHUB_REPO}/releases/tag/v{TEST_VERSION}"),
            "body": "notes",
            "assets": [
                { "name": format!("PyClipboardHistory-{TEST_VERSION}-portable-x64.zip"), "browser_download_url": "https://example.invalid/portable.zip", "size": 99 },
                { "name": format!("PyClipboardHistory-{TEST_VERSION}-x64.exe"), "browser_download_url": "https://example.invalid/app.exe", "size": 42 }
            ]
        })
        .to_string();
        let info = evaluate_latest_release(&json, "2026.1225.110000")
            .expect("API JSON 应可解析")
            .expect("应发现新版本");
        assert!(info.asset_name.is_none());
        assert!(info.download_url.is_none());
    }

    #[test]
    fn sanitizes_asset_names_to_single_segment() {
        assert_eq!(
            sanitize_asset_name("../PyClipboardHistory-1-x64.exe"),
            "PyClipboardHistory-1-x64.exe"
        );
        assert_eq!(
            sanitize_asset_name("evil.txt"),
            "PyClipboardHistory-setup.exe"
        );
        assert_eq!(sanitize_asset_name("a/b\\c.exe"), "abc.exe");
    }

    #[test]
    fn allowed_release_url_accepts_only_repo_github_https_releases() {
        assert!(is_allowed_release_url(&format!(
            "https://github.com/{GITHUB_REPO}/releases/tag/v{TEST_VERSION}"
        )));
        assert!(is_allowed_release_url(&format!(
            "https://github.com/{GITHUB_REPO}/releases/latest"
        )));
        assert!(is_allowed_release_url(&format!(
            "https://github.com/{GITHUB_REPO}/releases"
        )));

        let invalid = [
            "",
            "file:///C:/Windows/System32/SECURITY_AUDIT_MARKER.txt",
            "javascript:alert(1)",
            "audit-scheme://payload",
            "ms-msdt:/id",
            r"\\host\share\payload.exe",
            r"C:\Windows\System32\calc.exe",
            "http://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1",
            "https://evil.example/ID-VerNe/PyClipboardHistory/releases/tag/v1",
            "https://github.com/other/repo/releases/tag/v1",
            "https://github.com@evil.example/ID-VerNe/PyClipboardHistory/releases/tag/v1",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1@evil",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/../../evil",
            r"https://github.com/ID-VerNe/PyClipboardHistory/releases/tag\v1",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1 ",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\n",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\r\n",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\0",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\x1f",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\x7f",
        ];
        for url in invalid {
            assert!(
                !is_allowed_release_url(url),
                "expected invalid release URL to be rejected: {url:?}"
            );
        }
    }

    #[test]
    fn manifest_clamps_malicious_html_url_to_canonical_release_url() {
        let canonical = format!("https://github.com/{GITHUB_REPO}/releases/tag/v{TEST_VERSION}");
        let malicious_urls = [
            "file:///C:/Windows/System32/SECURITY_AUDIT_MARKER.txt",
            "javascript:alert(1)",
            "audit-scheme://launch",
            r"\\host\share\evil.exe",
            r"C:\Windows\System32\calc.exe",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\nHeader: x",
            "https://user@github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1",
        ];
        for bad_url in malicious_urls {
            let manifest = serde_json::json!({
                "schema": 1,
                "version": TEST_VERSION,
                "tag": format!("v{TEST_VERSION}"),
                "html_url": bad_url,
                "notes": "Security verification test",
                "signed": { "sums": TEST_SUMS, "sig": TEST_SIG }
            })
            .to_string();
            let info = evaluate_update_manifest(&manifest, "2026.1225.110000", &test_key())
                .expect("合法签名清单应通过并回退规范 URL")
                .expect("应发现新版本");
            assert_eq!(
                info.html_url, canonical,
                "malicious html_url {bad_url:?} must be clamped to canonical release URL"
            );
        }
    }

    #[test]
    fn api_release_clamps_malicious_html_url_to_canonical_release_url() {
        let canonical = format!("https://github.com/{GITHUB_REPO}/releases/tag/v{TEST_VERSION}");
        let malicious_urls = [
            "file:///C:/Windows/System32/cmd.exe",
            "javascript:alert(1)",
            "custom-proto://open",
            r"\\fileserver\share\run.bat",
            r"C:\Windows\notepad.exe",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1\x07",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v1@evil",
        ];
        for bad_url in malicious_urls {
            let json = serde_json::json!({
                "tag_name": format!("v{TEST_VERSION}"),
                "html_url": bad_url,
                "body": "notes",
                "assets": []
            })
            .to_string();
            let info = evaluate_latest_release(&json, "2026.1225.110000")
                .expect("API JSON 应可解析")
                .expect("应发现新版本");
            assert_eq!(
                info.html_url, canonical,
                "malicious API html_url {bad_url:?} must be clamped to canonical release URL"
            );
        }
    }

    #[test]
    fn loopback_update_base_endpoints_remain_supported() {
        let endpoints = UpdateEndpoints::from_base("http://127.0.0.1:18080/");
        assert_eq!(
            endpoints.manifest_url,
            format!("http://127.0.0.1:18080/{GITHUB_REPO}/releases/latest/download/update.json")
        );
        assert_eq!(
            endpoints.api_url,
            format!("http://127.0.0.1:18080/repos/{GITHUB_REPO}/releases/latest")
        );
    }
}
