//! 滑条拖动会话：一次拖动从「在本控件上按下」开始，到松手 / 拖出 / 窗口失焦收尾。
//!
//! 音量条和进度条共用这一套。核心只有一句：**只有从控件自己身上按下的拖动才算数**。
//! 在别处长按、拖进控件里不算——这正是「随便哪儿按着拖过去，滑条就跟着跳」的根因（#379）。
//!
//! 状态机不碰 GPUI，只记两件事：
//! * `active`：这次按压由本控件发起、还没松手。移出控件后继续跟随、外部热重载别回弹，
//!   都看它；松手 / 拖出窗口 / 窗口失焦才清。
//! * `dirty` + `last_touch`：音量拖动中改过、还没落盘。心跳问 [`DragSession::flush_due`]，
//!   停手够久就补一次落盘，但**不结束手势**——用户可能只是按住停了停，松手还得接着算。

use std::time::{Duration, Instant};

/// 停手这么久就把攒着的改动补落一次盘。
const IDLE_AFTER_STOP: Duration = Duration::from_millis(600);

#[derive(Debug)]
pub struct DragSession {
    /// 这次按压是否由本控件发起、且还没收尾。
    active: bool,
    /// 自上次落盘后有没有改过值。
    dirty: bool,
    /// 最近一次改值的时刻：心跳据此判断「停手够久」。
    last_touch: Option<Instant>,
    idle: Duration,
}

impl Default for DragSession {
    fn default() -> Self {
        Self::new(IDLE_AFTER_STOP)
    }
}

impl DragSession {
    pub fn new(idle: Duration) -> Self {
        Self {
            active: false,
            dirty: false,
            last_touch: None,
            idle,
        }
    }

    /// 在本控件上按下：从现在起算拖动中。
    pub fn begin(&mut self, now: Instant) {
        self.active = true;
        self.dirty = false;
        self.last_touch = Some(now);
    }

    /// 拖动中又改了一次值。返回 `true` 表示「正在拖，这次先别落盘」。
    pub fn touch(&mut self, now: Instant) -> bool {
        if self.active {
            self.dirty = true;
            self.last_touch = Some(now);
            true
        } else {
            false
        }
    }

    /// 现在还在拖吗（外部热重载靠它决定别回弹音量；续跟也靠它判断）。
    pub fn scrubbing(&self) -> bool {
        self.active
    }

    /// 还有没落盘的改动吗（音量在收尾时据此决定要不要补一次写盘）。
    pub fn unsaved(&self) -> bool {
        self.active && self.dirty
    }

    /// 停手够久、又有没落盘的改动：补一次落盘，返回 `true`。
    ///
    /// 不结束手势：用户可能只是按住停了一下，松手还要接着拖。
    pub fn flush_due(&mut self, now: Instant) -> bool {
        if !self.active || !self.dirty {
            return false;
        }
        let settled = self
            .last_touch
            .is_some_and(|at| now.saturating_duration_since(at) >= self.idle);
        if settled {
            self.dirty = false;
            true
        } else {
            false
        }
    }

    /// 安全兜底：真的丢了松手事件时，按住停得太久（远超正常情况下的一次停顿）就当它
    /// 结束了，别让会话永远挂着——否则热档常驻、外部音量重载也会被一直吞掉。
    pub fn abandon_if_stale(&mut self, now: Instant, max_idle: Duration) -> bool {
        let stale = self.active
            && self
                .last_touch
                .is_some_and(|at| now.saturating_duration_since(at) >= max_idle);
        if stale {
            self.finish()
        } else {
            false
        }
    }

    /// 收尾。返回 `true` 表示这次确实有一个从本控件开始的手势要收尾
    /// （进度条据此决定要不要把预览取出来提交）。
    ///
    /// 重复调用只会第一次返回 `true`。
    pub fn finish(&mut self) -> bool {
        let was = std::mem::replace(&mut self.active, false);
        self.dirty = false;
        self.last_touch = None;
        was
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_gesture_that_started_here_is_scrubbing() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        let start = Instant::now();
        assert!(!scrub.scrubbing(), "没按下就不算拖动中");
        assert!(!scrub.touch(start), "没在拖，照常落盘");
        scrub.begin(start);
        assert!(scrub.scrubbing());
        assert!(
            scrub.touch(start + Duration::from_millis(10)),
            "拖动中不落盘"
        );
    }

    #[test]
    fn finish_reports_the_gesture_once() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        scrub.begin(Instant::now());
        assert!(scrub.finish(), "这次确实有一个手势要收尾");
        assert!(!scrub.finish(), "同一个手势只报一次");
        assert!(!scrub.scrubbing(), "收尾后不再算拖动中");
    }

    #[test]
    fn unsaved_tracks_changes_until_flushed_or_finished() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        let start = Instant::now();
        scrub.begin(start);
        assert!(!scrub.unsaved(), "刚按下还没改值，无待落盘");
        assert!(scrub.touch(start), "改了一次");
        assert!(scrub.unsaved(), "有改动待落盘");
        assert!(scrub.flush_due(start + IDLE_AFTER_STOP), "停够久补一次落盘");
        assert!(!scrub.unsaved(), "补过之后不再算待落盘");
    }

    #[test]
    fn stale_gesture_is_abandoned_so_nothing_hangs_forever() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        let start = Instant::now();
        scrub.begin(start);
        let stale_after = Duration::from_secs(30);
        assert!(
            !scrub.abandon_if_stale(start + Duration::from_secs(5), stale_after),
            "5 秒还不算丢事件"
        );
        assert!(
            scrub.abandon_if_stale(start + stale_after, stale_after),
            "停太久当它结束，别让会话永远挂着"
        );
        assert!(!scrub.scrubbing(), "兜底收尾后不再算拖动中");
    }

    #[test]
    fn finish_without_a_gesture_is_a_no_op() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        assert!(!scrub.finish(), "没按下就松手不该补落盘");
    }

    #[test]
    fn idle_flush_saves_without_ending_the_gesture() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        let start = Instant::now();
        scrub.begin(start);
        assert!(scrub.touch(start), "拖动中改了一次");
        assert!(
            !scrub.flush_due(start + Duration::from_millis(100)),
            "才 100ms，不落盘"
        );
        assert!(scrub.flush_due(start + IDLE_AFTER_STOP), "停够久补一次落盘");
        assert!(!scrub.flush_due(start + IDLE_AFTER_STOP), "同一笔只补一次");
        assert!(scrub.scrubbing(), "补落盘不结束手势，松手还要接着算");
        assert!(
            scrub.touch(start + Duration::from_millis(900)),
            "还能接着拖"
        );
        assert!(
            scrub.flush_due(start + Duration::from_millis(900) + IDLE_AFTER_STOP),
            "又停了够久再补一次"
        );
    }

    #[test]
    fn idle_without_a_change_does_not_write() {
        let mut scrub = DragSession::new(IDLE_AFTER_STOP);
        let start = Instant::now();
        scrub.begin(start);
        assert!(
            !scrub.flush_due(start + IDLE_AFTER_STOP),
            "没改过值，停多久都不用落盘"
        );
    }
}
