//! 搜索增强：CJK 拼音派生与模糊兜底评分。
//!
//! 拼音派生对齐 Electron 版 `src/main/db.js` 的 `derivePinyinColumns`：
//! 连续非中文片段视为一个 token（`nonZh:'consecutive'`），`ü` 统一写作 `v`。
//!
//! 模糊评分对齐 Electron 版 fuse.js 的 `threshold: 0.3`（`ignoreLocation`、
//! 任意位置子串）：用「自由首尾的 Damerau-Levenshtein（OSA）」计算查询与
//! 文本任意子串的最小编辑距离，归一化后不超过阈值即命中。

use pinyin::ToPinyin;

/// 模糊兜底的最小查询长度（对齐 Electron 版的 `trim().length >= 4`）。
pub const MIN_FUZZY_QUERY_CHARS: usize = 4;

/// 模糊兜底最多返回的条数（Electron 版 `searchFuzzy(query, 50)`）。
pub const FUZZY_RESULT_LIMIT: i64 = 50;

/// 模糊命中阈值，对齐 fuse.js 的 `threshold: 0.3`。
pub const FUZZY_THRESHOLD: f64 = 0.3;

/// 单个字段参与模糊扫描的最大字符数。
///
/// 极端长的剪贴板内容（实测库中存在 6MB 的单条文本）若整段做编辑距离计算，
/// 单次兜底会阻塞查询线程 1s 以上；这里限制扫描前缀，覆盖绝大多数条目，
/// 超出部分仍可被 SQL 子串搜索命中（见 PR 的已知限制）。
const FUZZY_SCAN_CHARS: usize = 4_096;

/// 判断文本是否包含 CJK 统一表意文字（U+4E00–U+9FFF，与 Electron 正则一致）。
pub fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

/// 是否为 Electron 版认定的中文范围。
fn is_cjk(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
}

/// 派生全拼与首字母两列；文本不含 CJK 时返回 `None`（两列写 `NULL`）。
///
/// 规则：
/// - 连续 CJK 字符逐字取无调拼音作为独立音节；
/// - 连续非 CJK 片段整体作为一个 token；
/// - 全拼为所有 token 直接拼接，首字母取每个 token 首字符；
/// - `ü` / `Ü` 归一化为 `v` / `V`（对齐 pinyin-pro 的 `v: true`）。
pub fn derive_pinyin(content: &str) -> Option<(String, String)> {
    if !contains_cjk(content) {
        return None;
    }

    let mut full = String::with_capacity(content.len() * 2);
    let mut initials = String::new();
    let mut ascii_run = String::new();

    for ch in content.chars() {
        if !is_cjk(ch) {
            ascii_run.push(ch);
            continue;
        }
        // 中文之前的连续非中文片段先作为一个 token 收尾。
        flush_run(&mut ascii_run, &mut full, &mut initials);
        match ch.to_pinyin() {
            Some(pinyin) => {
                let plain = normalize_v(pinyin.plain());
                full.push_str(&plain);
                if let Some(first) = plain.chars().next() {
                    initials.push(first);
                }
            }
            // 极少数 CJK 字符没有读音数据：按原字符保留，避免丢字。
            None => {
                full.push(ch);
                initials.push(ch);
            }
        }
    }
    flush_run(&mut ascii_run, &mut full, &mut initials);

    Some((full, initials))
}

/// 把一个连续非中文片段作为单个 token 收尾。
fn flush_run(run: &mut String, full: &mut String, initials: &mut String) {
    if let Some(first) = run.chars().next() {
        full.push_str(run);
        initials.push(first);
    }
    run.clear();
}

/// 把拼音中的 `ü` 归一化为 `v`（与 Electron 版 pinyin-pro 的 `v: true` 对齐）。
fn normalize_v(plain: &str) -> String {
    if plain.contains(['ü', 'Ü']) {
        plain.replace('ü', "v").replace('Ü', "V")
    } else {
        plain.to_owned()
    }
}

/// 供模糊候选缓存使用：截断到扫描上限并转小写，避免为超长文本保留整份副本。
pub(crate) fn normalize_candidate(text: &str) -> String {
    text.chars()
        .take(FUZZY_SCAN_CHARS)
        .collect::<String>()
        .to_lowercase()
}

/// 将单个已小写化字符映射到 64 位位图中的确定位。
///
/// 哈希碰撞只会增加候选位图中的置位（可能增加误放行，绝不会漏掉真命中），
/// 因此基于该位图的剪枝是 100% 无损的。
#[inline]
pub(crate) fn char_bit(ch: char) -> u64 {
    let bit = match ch {
        'a'..='z' => (ch as u32) - ('a' as u32),
        '0'..='9' => 26 + (ch as u32) - ('0' as u32),
        c if c.is_ascii() => 36 + ((c as u32).wrapping_mul(0x9E37_79B1) >> 29),
        _ => 44 + (((ch as u32).wrapping_mul(0x9E37_79B1) >> 27) % 20),
    };
    1u64 << bit
}

/// 计算归一化文本的 64 位字符存在位图。
pub(crate) fn char_mask(text: &str) -> u64 {
    let mut mask = 0u64;
    for ch in text.chars() {
        mask |= char_bit(ch);
    }
    mask
}

/// 构造至少间隔一个字符的 `max_errors + 1` 段互不相交种子切片。
///
/// 在 OSA（受限 Damerau-Levenshtein）编辑距离中，单次删除、替换、内部插入或
/// 相邻字符换位最多破坏其中一个切片（换位仅涉及相邻两位，无法同时跨越间隔字符
/// 触及相邻两段）。因此当总编辑次数 ≤ `max_errors` 时，由鸽巢原理至少有一个
/// 种子切片原样出现在目标文本中，剪枝 100% 无损。
fn build_gap_seeds(chars: &[char], max_errors: usize) -> Vec<String> {
    let m = chars.len();
    if m < 2 * max_errors + 1 {
        return Vec::new();
    }
    let num_seeds = max_errors + 1;
    let usable = m - max_errors;
    let base_len = usable / num_seeds;
    let extra = usable % num_seeds;

    let mut seeds = Vec::with_capacity(num_seeds);
    let mut pos = 0;
    for r in 0..num_seeds {
        let len = base_len + usize::from(r < extra);
        seeds.push(chars[pos..pos + len].iter().collect());
        pos += len + 1;
    }
    seeds
}

/// 跨候选复用的模糊评分暂存缓冲区，避免在扫描万级候选时逐条分配 `Vec`。
#[derive(Debug, Default, Clone)]
pub struct FuzzyScratch {
    text: Vec<char>,
    im2: Vec<u16>,
    im1: Vec<u16>,
    cur: Vec<u16>,
}

impl FuzzyScratch {
    /// 创建一个空的暂存缓冲区；首次评分时按需扩容并在后续调用中复用。
    pub fn new() -> Self {
        Self::default()
    }
}

/// 一次模糊查询的预计算状态，避免对每个候选重复处理查询串。
#[derive(Debug, Clone)]
pub struct FuzzyQuery {
    chars: Vec<char>,
    max_errors: usize,
    char_mask: u64,
    seeds: Vec<String>,
}

impl FuzzyQuery {
    /// 由已 `trim` 的查询构造；长度不足时返回 `None`。
    pub fn new(query: &str) -> Option<Self> {
        let normalized = query.to_lowercase();
        let chars: Vec<char> = normalized.chars().collect();
        if chars.len() < MIN_FUZZY_QUERY_CHARS {
            return None;
        }
        let max_errors = (FUZZY_THRESHOLD * chars.len() as f64).floor() as usize;
        let char_mask = char_mask(&normalized);
        let seeds = build_gap_seeds(&chars, max_errors);
        Some(Self {
            chars,
            max_errors,
            char_mask,
            seeds,
        })
    }

    /// 阶段一 O(1) 位图预过滤：查询中缺失于候选字段的唯一字符数若超过
    /// `max_errors`，则编辑距离必然超阈，可直接跳过。
    #[inline]
    pub fn passes_mask(&self, field_mask: u64) -> bool {
        (self.char_mask & !field_mask).count_ones() as usize <= self.max_errors
    }

    /// 计算与文本（应为小写）的归一化最小编辑距离；超过阈值返回 `None`。
    pub fn score(&self, text: &str) -> Option<f64> {
        let mut scratch = FuzzyScratch::new();
        self.score_with_scratch(text, &mut scratch)
    }

    /// 复用 `FuzzyScratch` 缓冲区计算归一化最小编辑距离；超过阈值返回 `None`。
    pub fn score_with_scratch(&self, text: &str, scratch: &mut FuzzyScratch) -> Option<f64> {
        if text.is_empty() {
            return None;
        }
        let m = self.chars.len();
        // UTF-8 字节数 ≥ 字符数，可先用 O(1) 下界排除过短文本。
        if m > text.len() + self.max_errors {
            return None;
        }
        // 阶段二无损种子预过滤：至少有一个间隔切片必须原样出现在文本中。
        if !self.seeds.is_empty() && !self.seeds.iter().any(|seed| text.contains(seed.as_str())) {
            return None;
        }

        scratch.text.clear();
        scratch.text.extend(text.chars().take(FUZZY_SCAN_CHARS));
        let n = scratch.text.len();
        // 文本过短时最小距离至少是 m - n。
        // 此处同时保证进入 DP 时 m <= FUZZY_SCAN_CHARS + max_errors <= 5851 << u16::MAX。
        if m > n + self.max_errors {
            return None;
        }

        let row_len = n + 1;
        // 三行滚动 DP：`im2` = D[i-2]、`im1` = D[i-1]、`cur` 复用缓冲区。
        // 第 0 行全部置 0，允许匹配从文本任意位置开始（ignoreLocation）。
        scratch.im2.resize(row_len, 0);
        scratch.im1.clear();
        scratch.im1.resize(row_len, 0);
        scratch.cur.resize(row_len, 0);

        let query = &self.chars;
        let text_chars = &scratch.text[..n];
        let max_errors = self.max_errors as u16;
        let mut im2 = &mut scratch.im2[..row_len];
        let mut im1 = &mut scratch.im1[..row_len];
        let mut cur = &mut scratch.cur[..row_len];

        // 第 1 行无换位，且 im1 全为 0：D[1][j] = u16::from(q[0] != t[j-1])。
        {
            let q0 = query[0];
            cur[0] = 1;
            let mut row_min = 1u16;
            for (j, &tj) in text_chars.iter().enumerate() {
                let value = u16::from(q0 != tj);
                cur[j + 1] = value;
                row_min = row_min.min(value);
            }
            if row_min > max_errors {
                return None;
            }
            std::mem::swap(&mut im2, &mut im1);
            std::mem::swap(&mut im1, &mut cur);
        }

        for i in 2..=m {
            let qi = query[i - 1];
            let q_prev = query[i - 2];
            let mut prev_cur = i as u16;
            cur[0] = prev_cur;
            let mut row_min = prev_cur;
            let mut prev_im1 = im1[0];
            let mut prev_t = text_chars[0];

            // j = 1 无相邻换位可能。
            {
                let im1_j = im1[1];
                let cost = u16::from(qi != prev_t);
                let value = (im1_j + 1).min(prev_cur + 1).min(prev_im1 + cost);
                cur[1] = value;
                prev_cur = value;
                prev_im1 = im1_j;
                row_min = row_min.min(value);
            }

            for j in 2..=n {
                let tj = text_chars[j - 1];
                let im1_j = im1[j];
                let cost = u16::from(qi != tj);
                let mut value = (im1_j + 1).min(prev_cur + 1).min(prev_im1 + cost);
                // OSA transposition：相邻两个字符互换算 1 次编辑。
                if qi == prev_t && q_prev == tj {
                    value = value.min(im2[j - 2] + 1);
                }
                cur[j] = value;
                prev_cur = value;
                prev_im1 = im1_j;
                prev_t = tj;
                row_min = row_min.min(value);
            }
            // 每多处理一个查询字符，最小距离不会下降；超过阈值即可提前放弃。
            if row_min > max_errors {
                return None;
            }
            std::mem::swap(&mut im2, &mut im1);
            std::mem::swap(&mut im1, &mut cur);
        }

        // 最后一行允许在任意位置结束，取最小值即「文本任意子串」的最优距离。
        let best = im1.iter().copied().min().unwrap_or(m as u16);
        if best > max_errors {
            None
        } else {
            Some(best as f64 / m as f64)
        }
    }
}

/// 便捷版本：对单条文本做大小写不敏感的模糊评分。
pub fn fuzzy_score(query: &str, text: &str) -> Option<f64> {
    FuzzyQuery::new(query)?.score(&text.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_chinese_full_pinyin_and_initials() {
        assert_eq!(
            derive_pinyin("你好世界"),
            Some(("nihaoshijie".to_owned(), "nhsj".to_owned()))
        );
        assert_eq!(
            derive_pinyin("绿色"),
            Some(("lvse".to_owned(), "ls".to_owned()))
        );
    }

    #[test]
    fn derives_mixed_text_with_consecutive_non_chinese_token() {
        assert_eq!(
            derive_pinyin("hello你好"),
            Some(("hellonihao".to_owned(), "hnh".to_owned()))
        );
        // 非中文片段含空格/标点时整体作为一个 token，首字母取首字符。
        assert_eq!(
            derive_pinyin("Hi there 世界"),
            Some(("Hi there shijie".to_owned(), "Hsj".to_owned()))
        );
    }

    #[test]
    fn non_cjk_text_has_no_pinyin() {
        assert_eq!(derive_pinyin("hello world"), None);
        assert_eq!(derive_pinyin("12345"), None);
        assert_eq!(derive_pinyin(""), None);
    }

    #[test]
    fn cjk_range_matches_electron() {
        assert!(contains_cjk("你好"));
        assert!(!contains_cjk("héllo"));
        // U+3007（〇）不在 U+4E00–U+9FFF 内，与 Electron 正则一致。
        assert!(!contains_cjk("〇"));
    }

    #[test]
    fn fuzzy_matches_expected_typos() {
        // 两个必须命中的 typo 场景。
        assert!(fuzzy_score("welocme", "welcome to the app").is_some());
        assert!(fuzzy_score("nihoa", "nihao").is_some());

        // 完全匹配得 0 分。
        assert_eq!(fuzzy_score("nihao", "nihaoshijie"), Some(0.0));
        // 大小写不敏感。
        assert!(fuzzy_score("WELOCME", "Welcome").is_some());
    }

    #[test]
    fn fuzzy_rejects_unrelated_and_short_queries() {
        assert!(fuzzy_score("greenn", "welcome").is_none());
        assert!(fuzzy_score("ls", "lvseshenghuo").is_none());
        assert!(fuzzy_score("abc", "abcdef").is_none());
        // 阈值边界：7 字符允许 2 次编辑，3 次编辑（0.4286）应拒绝。
        assert!(fuzzy_score("welcome", "wxllxme").is_none());
    }

    #[test]
    fn fuzzy_ignores_location() {
        assert!(fuzzy_score("welcome", "say welcome here").is_some());
        assert!(fuzzy_score("welcome", "xwelcomex").is_some());
    }

    #[test]
    fn fuzzy_scans_huge_text_prefix_without_blowing_up() {
        let mut huge = String::from("welocme");
        huge.push_str(&"x".repeat(1_000_000));
        assert!(fuzzy_score("welocme", &huge).is_some());
    }

    /// 原始无预过滤、无缓冲复用的参考 OSA DP 实现，用于验证无损等价性。
    fn reference_osa_score(query: &str, text: &str) -> Option<f64> {
        let q: Vec<char> = query.to_lowercase().chars().collect();
        if q.len() < MIN_FUZZY_QUERY_CHARS {
            return None;
        }
        let max_errors = (FUZZY_THRESHOLD * q.len() as f64).floor() as usize;
        let t: Vec<char> = text.chars().take(FUZZY_SCAN_CHARS).collect();
        let m = q.len();
        if t.is_empty() || m > t.len() + max_errors {
            return None;
        }
        let n = t.len();
        let mut im2 = vec![0usize; n + 1];
        let mut im1 = vec![0usize; n + 1];
        let mut cur = vec![0usize; n + 1];

        for i in 1..=m {
            cur[0] = i;
            let mut row_min = usize::MAX;
            for j in 1..=n {
                let cost = usize::from(q[i - 1] != t[j - 1]);
                let mut value = (im1[j] + 1).min(cur[j - 1] + 1).min(im1[j - 1] + cost);
                if i > 1 && j > 1 && q[i - 1] == t[j - 2] && q[i - 2] == t[j - 1] {
                    value = value.min(im2[j - 2] + 1);
                }
                cur[j] = value;
                row_min = row_min.min(value);
            }
            if row_min > max_errors {
                return None;
            }
            std::mem::swap(&mut im2, &mut im1);
            std::mem::swap(&mut im1, &mut cur);
        }

        let best = (0..=n).map(|j| im1[j]).min().unwrap_or(m);
        if best > max_errors {
            None
        } else {
            Some(best as f64 / m as f64)
        }
    }

    #[test]
    fn prefilter_and_scratch_match_reference_osa_exactly() {
        let queries = [
            "abcd",               // m=4, max_errors=1
            "nihoa",              // m=5, max_errors=1, transposition
            "welcom",             // m=6, max_errors=1
            "welocme",            // m=7, max_errors=2, transposition
            "welcome!",           // m=8, max_errors=2
            "nihaoshij",          // m=9, max_errors=2, pinyin
            "authentcaton_c",     // m=14, max_errors=4, deletions + suffix
            "你好世界",           // m=4 CJK, max_errors=1
            "剪贴板历史记录搜索", // m=9 CJK, max_errors=2
            "rust_async_2026",    // m=15 mixed digits/symbols
        ];

        // 覆盖 ASCII、CJK、拼音、换位边界、阈值边界与 4096 字符边界。
        let near_end_4096 = format!("{}welcome{}", "z".repeat(4080), "q".repeat(50));
        let past_4096 = format!("{}welcome", "z".repeat(4100));
        let exact_4096_boundary = format!("{}welc", "z".repeat(4092));

        let candidates: Vec<String> = vec![
            "".to_owned(),
            "abc".to_owned(),
            "abdc".to_owned(),
            "acbd".to_owned(),
            "bacd".to_owned(),
            "axcd".to_owned(),
            "abxd".to_owned(),
            "welcome to the app".to_owned(),
            "weclome to the app".to_owned(),
            "ewlcome".to_owned(),
            "welocem".to_owned(),
            "wxllxme".to_owned(),
            "nihao".to_owned(),
            "nihaoshijie".to_owned(),
            "nhiaoshjiie".to_owned(),
            "authentication_config_handler".to_owned(),
            "auhtentication_c".to_owned(),
            "你好世界欢迎使用".to_owned(),
            "你世好界".to_owned(),
            "剪贴板历是记录搜素引擎".to_owned(),
            "rust_ayncs_2026_release".to_owned(),
            "completely unrelated 1234567890".to_owned(),
            near_end_4096,
            past_4096,
            exact_4096_boundary,
        ];

        let mut scratch = FuzzyScratch::new();
        for query in &queries {
            let fq = FuzzyQuery::new(query).expect("合法查询应构造成功");
            for raw in &candidates {
                let norm = normalize_candidate(raw);
                let mask = char_mask(&norm);
                let expected = reference_osa_score(query, &norm);
                let actual = if fq.passes_mask(mask) {
                    fq.score_with_scratch(&norm, &mut scratch)
                } else {
                    None
                };
                assert_eq!(
                    actual,
                    expected,
                    "query={query:?}, candidate_len={} 评分不一致",
                    norm.len()
                );
                assert_eq!(
                    fq.score(&norm),
                    expected,
                    "query={query:?} 的 score() 应与参考实现一致"
                );
            }
        }
    }

    #[test]
    fn gap_seeds_never_miss_transpositions_at_every_position() {
        // 对长度为 4..=16 的查询，枚举所有单次和两次相邻换位，验证无任何漏判。
        let alphabet = "abcdefghijklmnop";
        let mut scratch = FuzzyScratch::new();
        for m in 4..=16 {
            let query = &alphabet[..m];
            let fq = FuzzyQuery::new(query).unwrap();
            let base: Vec<char> = query.chars().collect();

            // 所有单次相邻换位
            for i in 0..(m - 1) {
                let mut mutated = base.clone();
                mutated.swap(i, i + 1);
                let text: String = mutated.into_iter().collect();
                let expected = reference_osa_score(query, &text);
                let mask = char_mask(&text);
                let actual = if fq.passes_mask(mask) {
                    fq.score_with_scratch(&text, &mut scratch)
                } else {
                    None
                };
                assert_eq!(actual, expected, "m={m}, swap={i}");
            }

            // 所有两次互不重叠的相邻换位
            for i in 0..(m - 1) {
                for j in (i + 2)..(m - 1) {
                    let mut mutated = base.clone();
                    mutated.swap(i, i + 1);
                    mutated.swap(j, j + 1);
                    let text: String = mutated.into_iter().collect();
                    let expected = reference_osa_score(query, &text);
                    let mask = char_mask(&text);
                    let actual = if fq.passes_mask(mask) {
                        fq.score_with_scratch(&text, &mut scratch)
                    } else {
                        None
                    };
                    assert_eq!(actual, expected, "m={m}, swaps=({i},{j})");
                }
            }
        }
    }

    #[test]
    fn scratch_reuses_buffers_without_reallocating_across_candidates() {
        let fq = FuzzyQuery::new("welocme").unwrap();
        let mut scratch = FuzzyScratch::new();
        let first = format!("prefix {} suffix", "a".repeat(200));
        let _ = fq.score_with_scratch(&first, &mut scratch);

        let text_cap = scratch.text.capacity();
        let im2_cap = scratch.im2.capacity();
        let im1_cap = scratch.im1.capacity();
        let cur_cap = scratch.cur.capacity();
        assert!(text_cap > 0 && im2_cap > 0 && im1_cap > 0 && cur_cap > 0);

        for i in 0..500 {
            let candidate = format!("item {i}: welcome to clipboard history");
            let score = fq.score_with_scratch(&candidate, &mut scratch);
            assert!(score.is_some());
        }

        assert_eq!(scratch.text.capacity(), text_cap);
        assert_eq!(scratch.im2.capacity(), im2_cap);
        assert_eq!(scratch.im1.capacity(), im1_cap);
        assert_eq!(scratch.cur.capacity(), cur_cap);
    }
}
