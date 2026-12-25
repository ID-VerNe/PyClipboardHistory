//! 更新 exe 下载、SHA-256 校验与原子落盘。

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::state::part_path;

const READ_CHUNK: usize = 64 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// 计算文件的 SHA-256（小写十六进制）。
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|err| format!("打开 {} 失败: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; READ_CHUNK];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| format!("读取 {} 失败: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn remove_if_exists(path: &Path) {
    if let Err(err) = std::fs::remove_file(path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            eprintln!("[update] 删除临时文件 {} 失败: {err}", path.display());
        }
    }
}

fn download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .user_agent(&format!(
            "PyClipboardHistory-updater/{}",
            super::current_version()
        ))
        .build()
}

/// 下载 `url` 到 `dest_final`，校验大小与 SHA-256 后才 rename 为最终文件。
///
/// 下载过程写入 `<dest_final>.part`；任何失败都会清理 `.part`，不会留下半成品。
/// `on_progress(downloaded_bytes, total_bytes, speed_bps)` 约每 100ms 回调一次（下载线程内）。
pub fn download_and_verify(
    url: &str,
    dest_final: &Path,
    expected_sha256: &str,
    expected_size: Option<u64>,
    mut on_progress: impl FnMut(u64, Option<u64>, u64),
) -> Result<(), String> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if !is_valid_sha256_hex(&expected) {
        return Err("更新清单中的 SHA-256 非法".to_owned());
    }
    if let Some(parent) = dest_final.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("创建更新目录 {} 失败: {err}", parent.display()))?;
    }
    let part = part_path(dest_final);
    remove_if_exists(&part);

    let response = download_agent()
        .get(url)
        .set("Accept", "application/octet-stream")
        .call()
        .map_err(|err| format!("下载更新失败: {err}"))?;
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("下载更新返回 HTTP {status}"));
    }
    let content_length = response
        .header("Content-Length")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0);
    let total = content_length.or(expected_size);

    let mut reader = response.into_reader();
    let mut file = File::create(&part)
        .map_err(|err| format!("创建临时下载文件 {} 失败: {err}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; READ_CHUNK];
    let mut downloaded: u64 = 0;
    let mut last_report = Instant::now();
    let mut last_bytes: u64 = 0;
    let mut last_speed: u64 = 0;

    let result: Result<(), String> = (|| {
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|err| format!("读取更新数据失败: {err}"))?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])
                .map_err(|err| format!("写入更新数据失败: {err}"))?;
            hasher.update(&buffer[..read]);
            downloaded += read as u64;
            let elapsed = last_report.elapsed();
            if elapsed >= PROGRESS_INTERVAL {
                last_speed = (((downloaded - last_bytes) as f64) / elapsed.as_secs_f64()) as u64;
                last_bytes = downloaded;
                last_report = Instant::now();
                on_progress(downloaded, total, last_speed);
            }
        }
        file.flush()
            .map_err(|err| format!("刷新更新文件失败: {err}"))?;
        drop(file);

        if let Some(expected_size) = expected_size {
            if downloaded != expected_size {
                return Err(format!(
                    "更新文件大小不符：期望 {expected_size} 字节，实际 {downloaded} 字节"
                ));
            }
        }
        let actual = format!("{:x}", hasher.finalize());
        if actual != expected {
            return Err(format!(
                "更新文件 SHA-256 校验失败：期望 {expected}，实际 {actual}"
            ));
        }
        Ok(())
    })();

    if let Err(err) = result {
        remove_if_exists(&part);
        return Err(err);
    }

    on_progress(downloaded, total, last_speed);
    if dest_final.exists() {
        remove_if_exists(dest_final);
    }
    std::fs::rename(&part, dest_final).map_err(|err| {
        remove_if_exists(&part);
        format!("重命名下载文件失败: {err}")
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn serve_once(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地端口失败");
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        format!("http://{address}/PyClipboardHistory-test-x64.exe")
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    #[test]
    fn downloads_verifies_and_renames_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("PyClipboardHistory-1-x64.exe");
        let body = vec![7u8; 300 * 1024];
        let url = serve_once(body.clone());
        let mut reports = Vec::new();
        download_and_verify(
            &url,
            &dest,
            &sha256_hex(&body),
            Some(body.len() as u64),
            |downloaded, total, _speed| reports.push((downloaded, total)),
        )
        .expect("下载应成功");
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert!(!part_path(&dest).exists());
        assert!(
            reports
                .iter()
                .any(|(downloaded, total)| *downloaded == body.len() as u64
                    && *total == Some(body.len() as u64))
        );
        assert_eq!(sha256_file(&dest).unwrap(), sha256_hex(&body));
    }

    #[test]
    fn checksum_mismatch_removes_partial_download() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("PyClipboardHistory-1-x64.exe");
        let body = b"evil payload".to_vec();
        let url = serve_once(body.clone());
        let err = download_and_verify(
            &url,
            &dest,
            &"0".repeat(64),
            Some(body.len() as u64),
            |_, _, _| {},
        )
        .expect_err("哈希不符必须失败");
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn size_mismatch_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("PyClipboardHistory-1-x64.exe");
        let body = b"short".to_vec();
        let url = serve_once(body.clone());
        let err = download_and_verify(
            &url,
            &dest,
            &sha256_hex(&body),
            Some(body.len() as u64 + 10),
            |_, _, _| {},
        )
        .expect_err("大小不符必须失败");
        assert!(err.contains("大小不符"), "unexpected error: {err}");
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
    }
}
