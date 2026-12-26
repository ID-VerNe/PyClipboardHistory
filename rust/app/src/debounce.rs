//! 搜索输入防抖。
//!
//! 输入变化后等待固定时长再查询；IME 组合期间只推迟截止时间，不触发查询，
//! 避免拼音逐字母输入造成抖动。

use std::time::{Duration, Instant};

/// 默认防抖时长（与 Electron 版一致）。
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(300);

/// 纯逻辑防抖状态机，`Instant` 由调用方注入，便于单测。
#[derive(Debug, Clone)]
pub struct QueryDebounce {
    delay: Duration,
    /// 下一次允许查询的时刻；`None` 表示没有待处理变化。
    deadline: Option<Instant>,
    /// 待查询的最新文本。
    pending_text: Option<String>,
    /// 最近一次记录的文本，用于过滤“值未变化”的重复通知。
    last_text: Option<String>,
}

impl QueryDebounce {
    /// 使用指定防抖时长创建。
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            deadline: None,
            pending_text: None,
            last_text: None,
        }
    }

    /// 记录一次输入变化；文本与上次相同时忽略。
    pub fn note_change(&mut self, text: &str, now: Instant) {
        if self.last_text.as_deref() == Some(text) {
            return;
        }
        self.last_text = Some(text.to_owned());
        self.pending_text = Some(text.to_owned());
        self.deadline = Some(now + self.delay);
    }

    /// 是否有待触发的查询。
    pub fn has_pending(&self) -> bool {
        self.deadline.is_some()
    }

    /// 距离到期还剩多久（已到期返回 0）。
    pub fn remaining(&self, now: Instant) -> Duration {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or_default()
    }

    /// 轮询：到期且不在 IME 组合中时返回待查询文本。
    ///
    /// `ime_busy` 为真时只把截止时间顺延到 `now + delay`，不触发查询。
    pub fn poll(&mut self, now: Instant, ime_busy: bool) -> Option<String> {
        self.deadline?;
        if ime_busy {
            self.deadline = Some(now + self.delay);
            return None;
        }
        if now >= self.deadline? {
            self.deadline = None;
            return self.pending_text.take();
        }
        None
    }

    /// 立即取出待查询文本（用于用户按 Enter 跳过防抖等待）。
    ///
    /// `ime_busy` 为真时不触发、保留待处理状态并返回 `None`。
    pub fn flush(&mut self, ime_busy: bool) -> Option<String> {
        if ime_busy {
            return None;
        }
        self.deadline?;
        self.deadline = None;
        self.pending_text.take()
    }

    /// 程序化改动搜索文本后清空待处理状态（不触发查询）。
    pub fn reset(&mut self) {
        self.deadline = None;
        self.pending_text = None;
        self.last_text = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_DEBOUNCE, QueryDebounce};
    use std::time::{Duration, Instant};

    #[test]
    fn fires_after_delay() {
        let mut debounce = QueryDebounce::new(DEFAULT_DEBOUNCE);
        let start = Instant::now();
        debounce.note_change("abc", start);

        assert!(debounce.has_pending());
        assert_eq!(
            debounce.poll(start + Duration::from_millis(299), false),
            None
        );
        assert_eq!(
            debounce.poll(start + DEFAULT_DEBOUNCE, false),
            Some("abc".to_owned())
        );
        assert!(!debounce.has_pending());
        assert_eq!(debounce.poll(start + Duration::from_secs(1), false), None);
    }

    #[test]
    fn later_input_restarts_timer() {
        let mut debounce = QueryDebounce::new(DEFAULT_DEBOUNCE);
        let start = Instant::now();
        debounce.note_change("a", start);
        debounce.note_change("ab", start + Duration::from_millis(100));

        assert_eq!(
            debounce.poll(start + Duration::from_millis(350), false),
            None
        );
        assert_eq!(
            debounce.poll(start + Duration::from_millis(400), false),
            Some("ab".to_owned())
        );
    }

    #[test]
    fn ime_composition_postpones_instead_of_firing() {
        let mut debounce = QueryDebounce::new(DEFAULT_DEBOUNCE);
        let start = Instant::now();
        debounce.note_change("nihao", start);

        assert_eq!(debounce.poll(start + DEFAULT_DEBOUNCE, true), None);
        assert_eq!(
            debounce.poll(start + Duration::from_millis(500), true),
            None
        );
        // 组合期间截止时间会被顺延到 500 + 300 = 800ms。
        assert_eq!(
            debounce.poll(start + Duration::from_millis(700), false),
            None
        );
        assert_eq!(
            debounce.poll(start + Duration::from_millis(800), false),
            Some("nihao".to_owned())
        );
    }

    #[test]
    fn identical_text_does_not_reschedule() {
        let mut debounce = QueryDebounce::new(DEFAULT_DEBOUNCE);
        let start = Instant::now();
        debounce.note_change("same", start);
        debounce.note_change("same", start + Duration::from_millis(200));

        assert_eq!(
            debounce.poll(start + DEFAULT_DEBOUNCE, false),
            Some("same".to_owned())
        );
    }

    #[test]
    fn reset_discards_pending_query() {
        let mut debounce = QueryDebounce::new(DEFAULT_DEBOUNCE);
        let start = Instant::now();
        debounce.note_change("temp", start);
        debounce.reset();

        assert!(!debounce.has_pending());
        assert_eq!(debounce.poll(start + Duration::from_secs(1), false), None);
    }

    #[test]
    fn flush_returns_pending_query_immediately_unless_ime_busy() {
        let mut debounce = QueryDebounce::new(DEFAULT_DEBOUNCE);
        let start = Instant::now();
        assert_eq!(debounce.flush(false), None);

        debounce.note_change("fast", start);
        assert!(debounce.has_pending());
        // IME 组合期间不冲刷，保留待处理状态。
        assert_eq!(debounce.flush(true), None);
        assert!(debounce.has_pending());

        // 非 IME 态立即冲刷，并清空待处理状态，后续 poll 不再重复触发。
        assert_eq!(debounce.flush(false), Some("fast".to_owned()));
        assert!(!debounce.has_pending());
        assert_eq!(debounce.flush(false), None);
        assert_eq!(debounce.poll(start + DEFAULT_DEBOUNCE, false), None);
    }
}
