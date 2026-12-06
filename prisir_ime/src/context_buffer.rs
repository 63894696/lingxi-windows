//! R1 词级重排 — 提交自缓冲与上下文失效判定。
//!
//! 设计要点(对齐 `灵犀输入法词级与短语级补全方案-2026-12-05` 第三节):
//!   - 输入法在 commit 之后不再拥有那段文字,不能依赖宿主 `surrounding text`
//!     (Windows TSF 覆盖残缺、fcitx5 基本不可用),故自己记住 commit 过的内容。
//!   - 环形缓冲 64 字,只存中文候选上屏文本;英文/数字直通不上屏的字不进缓冲。
//!   - 失效条件写死(任一命中即整个缓冲作废):
//!       · 光标移动/选区变化(用户动过光标 → 「上一句」可能来自别的段落)
//!       · 删除/回退超出缓冲尾部
//!       · 切换输入框 / 切换应用
//!       · 空闲 > 60s
//!     不清空就会给出错误上下文的联想 — 这正是搜狗那类荒诞补词的成因之一。
//!   - 纯 std,不碰 DB/平台 API,便于单测;平台层在对应事件里调用 invalidate()。

use std::time::{Duration, Instant};

/// 环形缓冲容量(按 Unicode 字计,不是字节)。
pub const BUFFER_CAP: usize = 64;

/// 缓冲失效空闲阈值:超过 60s 未 commit 视为语境已断。
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// 是否可作为中文补全语境的字符。CJK 统一表意文字(含扩展 A)才算;
/// 英文/数字/标点/空白一律排除,避免污染 bigram 统计。
fn is_context_char(ch: char) -> bool {
    matches!(ch, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}')
}

/// 缓冲失效原因(诊断/埋点用;判定逻辑本身只看是否失效)。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InvalidateReason {
    CursorMoved,
    Deleted,
    FocusLost,
    AppSwitched,
    Idle,
}

/// 提交文本的自缓冲。线程安全性由调用方(ImeEngine 的 FFI 层)保证:
/// 输入法事件串行到达,不存在并发 push/invalidate。
#[derive(Debug)]
pub struct CommitBuffer {
    /// 最近提交的字符(按字),顺序为从旧到新。
    chars: Vec<char>,
    last_commit: Option<Instant>,
    /// 供诊断:最近一次失效原因,null = 从未失效/已清空。
    last_invalidated: Option<InvalidateReason>,
}

impl Default for CommitBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl CommitBuffer {
    pub fn new() -> Self {
        Self {
            chars: Vec::with_capacity(BUFFER_CAP),
            last_commit: None,
            last_invalidated: None,
        }
    }

    /// 追加一次 commit 的文本。空串或无有效字符时忽略(不刷新空闲计时)。
    /// 超过容量时丢弃最老的字(环形语义)。
    pub fn push(&mut self, text: &str) {
        let mut added = false;
        for ch in text.chars() {
            // 只保留 CJK 统一表意文字:英文/数字/标点/空白不构成中文语境,
            // 且会稀释尾字 bigram 命中率(方案:英文直通不上屏的字不进缓冲)。
            if !is_context_char(ch) {
                continue;
            }
            if self.chars.len() == BUFFER_CAP {
                self.chars.remove(0);
            }
            self.chars.push(ch);
            added = true;
        }
        if added {
            self.last_commit = Some(Instant::now());
        }
    }

    /// 缓冲尾部的上下文串(给 bigram 取尾字/尾词用)。`n` 为要取的字(Unicode scalar)数。
    /// 缓冲失效时返回 None;空闲超时惰性判定在此完成(不依赖定时器)。
    pub fn tail(&self, n: usize) -> Option<String> {
        if self.is_expired() || self.chars.is_empty() {
            return None;
        }
        let take = n.min(self.chars.len());
        Some(self.chars[self.chars.len() - take..].iter().collect())
    }

    /// 尾字(最近提交的一个有效字符)。bigram 重排的核心信号。
    pub fn last_char(&self) -> Option<char> {
        if self.is_expired() {
            return None;
        }
        self.chars.last().copied()
    }

    /// 是否有可用上下文(未失效、非空、未超时)。
    pub fn has_context(&self) -> bool {
        !self.is_expired() && !self.chars.is_empty()
    }

    /// 空闲超时判定:从未 commit 或距上次 commit 超过 60s 即失效。
    fn is_expired(&self) -> bool {
        match self.last_commit {
            None => true,
            Some(t) => t.elapsed() > IDLE_TIMEOUT,
        }
    }

    /// 作废整个缓冲。平台层在:光标移动、删除/回退越界、切窗、切应用、空闲重置时调用。
    pub fn invalidate(&mut self, reason: InvalidateReason) {
        self.chars.clear();
        self.last_commit = None;
        self.last_invalidated = Some(reason);
    }

    /// 删除/回退:n 个字符。若 n >= 缓冲长度则整个作废(用户删到缓冲之外),
    /// 否则只截掉尾部 n 个字并刷新计时(视为仍在同语境)。
    pub fn backspace(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        if n >= self.chars.len() {
            self.invalidate(InvalidateReason::Deleted);
            return;
        }
        let keep = self.chars.len() - n;
        self.chars.truncate(keep);
        if self.chars.is_empty() {
            self.last_commit = None;
        } else {
            self.last_commit = Some(Instant::now());
        }
    }

    pub fn len(&self) -> usize {
        self.chars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn last_invalidated(&self) -> Option<InvalidateReason> {
        self.last_invalidated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_accumulates_and_trims_to_cap() {
        let mut b = CommitBuffer::new();
        for _ in 0..BUFFER_CAP + 10 {
            b.push("中");
        }
        assert_eq!(b.len(), BUFFER_CAP);
        assert_eq!(b.tail(3), Some("中中中".to_string()));
    }

    #[test]
    fn tail_returns_last_n_chars() {
        let mut b = CommitBuffer::new();
        b.push("今天天气");
        b.push("不错");
        assert_eq!(b.tail(3), Some("气不错".to_string()));
        assert_eq!(b.last_char(), Some('错'));
    }

    #[test]
    fn whitespace_does_not_enter_buffer_or_refresh_idle() {
        let mut b = CommitBuffer::new();
        b.push("你好");
        b.push("  \n");
        assert_eq!(b.len(), 2);
        assert_eq!(b.last_char(), Some('好'));
    }

    #[test]
    fn invalidate_clears_everything() {
        let mut b = CommitBuffer::new();
        b.push("你好世界");
        b.invalidate(InvalidateReason::CursorMoved);
        assert!(b.is_empty());
        assert!(b.tail(1).is_none());
        assert!(b.last_char().is_none());
        assert_eq!(b.last_invalidated(), Some(InvalidateReason::CursorMoved));
    }

    #[test]
    fn backspace_truncates_then_invalidates_when_overrun() {
        let mut b = CommitBuffer::new();
        b.push("你好世界");
        b.backspace(1);
        assert_eq!(b.tail(3), Some("你好世".to_string()));
        b.backspace(10);
        assert!(b.is_empty());
        assert_eq!(b.last_invalidated(), Some(InvalidateReason::Deleted));
    }

    #[test]
    fn fresh_buffer_has_no_context() {
        let b = CommitBuffer::new();
        assert!(!b.has_context());
        assert!(b.tail(1).is_none());
    }
}
