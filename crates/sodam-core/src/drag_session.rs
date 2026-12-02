//! 滑条拖动会话：一次拖动从「在本控件上按下」开始，到松手 / 拖出 / 窗口失焦收尾。
//!
//! 音量条和进度条共用这一套。核心只有一句：**只有从控件自己身上按下的拖动才算数**。
//! 在别处长按、拖进控件里不算：只有从控件自己身上按下，才开始一次拖动。
//!
//! 状态机不碰 GPUI，只记两件事：
//! * `active`：这次按压由本控件发起、还没松手。移出控件后继续跟随、外部热重载别回弹，
//!   都看它；松手 / 拖出窗口 / 窗口失焦才清。
//! * `dirty` + `last_touch`：音量拖动中改过、还没落盘。心跳问 [`DragSession::flush_due`]，
//!   停手够久就补一次落盘，但**不结束手势**——用户可能只是按住停了停，松手还得接着算。
//!
//! 刻意不做「停手多久就当拖动结束」：按着不动和丢了松手事件在纯时间上分不开，按时间收尾
//! 会把「按住犹豫一会儿再拖」误判成结束。收尾交给真实的鼠标事件（见上层）。

use std::time::{Duration, Instant};

/// 停手这么久就把攒着的改动补落一次盘。
const IDLE_AFTER_STOP: Duration = Duration::from_millis(600);

#[derive(Debug, Default)]
pub struct DragSession {
    /// 这次按压是否由本控件发起、且还没收尾。
    active: bool,
    /// 自上次落盘后有没有改过值。
    dirty: bool,
    /// 最近一次改值的时刻：心跳据此判断「停手够久」。
    last_touch: Option<Instant>,
}

impl DragSession {
    /// 在本控件上按下：从现在起算拖动中。
    ///
    /// 不清 `dirty`：上一次拖动如果丢了松手、还有没落盘的改动，留着让这次收尾时补写，
    /// 别让一次新按下把它吞掉。新按下后一旦改值，`touch` 会再把它置真。
    pub fn begin(&mut self, now: Instant) {
        self.active = true;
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

    /// 标记「还有没落盘的改动」。用在外部重载丢弃了不同音量、但内存保留了旧值时：
    /// 那份额外保留的值也要在收尾时落盘，否则盘上留着的是外部那个值。
    pub fn mark_unsaved(&mut self) {
        if self.active {
            self.dirty = true;
        }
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
            .is_some_and(|at| now.saturating_duration_since(at) >= IDLE_AFTER_STOP);
        if settled {
            self.dirty = false;
            true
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

/// 把窗口 x 换算成滑条轨道上的 0~1 比例。
///
/// 轨道位置和宽度由画布测量后传进来，`thumb` 是滑块直径。滑块左右各占半个直径，
/// 真正能走的行程是「轨道宽 − 滑块直径」；指针先减去半个滑块再除行程，按在滑块中心时
/// 算出来的比例正好等于当前值，不会第一帧就跳（#377）。
///
/// 宽度 / 滑块量不到有效值（未测量、退化成点、滑块比轨道还宽）就返回 `None`，
/// 调用方据此跳过本次换算。超出两端的值夹到 [0, 1]。
pub fn slider_fraction(left: f32, width: f32, x: f32, thumb: f32) -> Option<f32> {
    // 宽度和滑块都得是有限值；滑块不能是负数。
    if !width.is_finite() || !thumb.is_finite() || thumb < 0.0 {
        return None;
    }
    let travel = width - thumb;
    // 行程得大于 1 个像素才能换算；NaN / 无穷已挡在上面，这里只剩退化点。
    if travel <= 1.0 {
        return None;
    }
    Some(((x - left - thumb / 2.0) / travel).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_gesture_that_started_here_is_scrubbing() {
        let mut scrub = DragSession::default();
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
        let mut scrub = DragSession::default();
        scrub.begin(Instant::now());
        assert!(scrub.finish(), "这次确实有一个手势要收尾");
        assert!(!scrub.finish(), "同一个手势只报一次");
        assert!(!scrub.scrubbing(), "收尾后不再算拖动中");
    }

    #[test]
    fn finish_without_a_gesture_is_a_no_op() {
        let mut scrub = DragSession::default();
        assert!(!scrub.finish(), "没按下就松手不该补落盘");
    }

    #[test]
    fn unsaved_tracks_changes_until_flushed_or_finished() {
        let mut scrub = DragSession::default();
        let start = Instant::now();
        scrub.begin(start);
        assert!(!scrub.unsaved(), "刚按下还没改值，无待落盘");
        assert!(scrub.touch(start), "改了一次");
        assert!(scrub.unsaved(), "有改动待落盘");
        assert!(scrub.flush_due(start + IDLE_AFTER_STOP), "停够久补一次落盘");
        assert!(!scrub.unsaved(), "补过之后不再算待落盘");
    }

    #[test]
    fn idle_flush_saves_without_ending_the_gesture() {
        let mut scrub = DragSession::default();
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
        let mut scrub = DragSession::default();
        let start = Instant::now();
        scrub.begin(start);
        assert!(
            !scrub.flush_due(start + IDLE_AFTER_STOP),
            "没改过值，停多久都不用落盘"
        );
    }

    #[test]
    fn mark_unsaved_flags_a_clean_active_gesture() {
        let mut scrub = DragSession::default();
        scrub.mark_unsaved();
        assert!(!scrub.unsaved(), "没在拖时标记无效");
        scrub.begin(Instant::now());
        assert!(!scrub.unsaved(), "刚按下还是干净的");
        scrub.mark_unsaved();
        assert!(scrub.unsaved(), "标记之后收尾要落盘");
    }

    #[test]
    fn begin_keeps_a_pending_dirty_change() {
        let mut scrub = DragSession::default();
        let start = Instant::now();
        scrub.begin(start);
        assert!(scrub.touch(start), "改了一次，有未落盘");
        // 上一次没落盘就又开始（比如丢了松手再按）：dirty 不能被清掉。
        scrub.begin(start + Duration::from_millis(50));
        assert!(scrub.unsaved(), "带着旧 dirty 再 begin，仍算待落盘");
        assert!(scrub.finish(), "收尾要有一次补写");
    }

    #[test]
    fn fraction_maps_and_clamps_into_the_track() {
        // 轨道从 x=100 起、宽 200、不计滑块（thumb=0）：中点正好 0.5，两端外夹到 0 / 1。
        assert_eq!(slider_fraction(100.0, 200.0, 200.0, 0.0), Some(0.5));
        assert_eq!(
            slider_fraction(100.0, 200.0, 50.0, 0.0),
            Some(0.0),
            "左端外"
        );
        assert_eq!(
            slider_fraction(100.0, 200.0, 400.0, 0.0),
            Some(1.0),
            "右端外"
        );
        assert_eq!(
            slider_fraction(100.0, 200.0, 100.0, 0.0),
            Some(0.0),
            "正好左端"
        );
        assert_eq!(
            slider_fraction(100.0, 200.0, 300.0, 0.0),
            Some(1.0),
            "正好右端"
        );
    }

    #[test]
    fn fraction_keeps_the_thumb_center_under_the_pointer() {
        // 音量条：轨道宽 96、滑块 11 —— 行程 85，滑块中心从 5.5 走到 90.5（#377）。
        // 按在滑块中心不跳：贴左端 5.5 是 0，贴右端 90.5 是 1，正中间 48 是 0.5。
        assert_eq!(slider_fraction(0.0, 96.0, 5.5, 11.0), Some(0.0));
        assert_eq!(slider_fraction(0.0, 96.0, 90.5, 11.0), Some(1.0));
        assert_eq!(slider_fraction(0.0, 96.0, 48.0, 11.0), Some(0.5));
        // 两端外照旧夹住。
        assert_eq!(slider_fraction(0.0, 96.0, -10.0, 11.0), Some(0.0), "左端外");
        assert_eq!(slider_fraction(0.0, 96.0, 200.0, 11.0), Some(1.0), "右端外");
    }

    #[test]
    fn fraction_needs_a_usable_width() {
        assert_eq!(
            slider_fraction(100.0, 0.0, 150.0, 0.0),
            None,
            "宽度 0 没法换算"
        );
        assert_eq!(
            slider_fraction(100.0, 1.0, 150.0, 0.0),
            None,
            "宽度 1 当退化点"
        );
        assert_eq!(
            slider_fraction(100.0, f32::NAN, 150.0, 0.0),
            None,
            "宽度 NaN"
        );
        assert_eq!(
            slider_fraction(100.0, 10.0, 105.0, 11.0),
            None,
            "滑块比轨道还宽，没有行程"
        );
        assert_eq!(
            slider_fraction(100.0, 200.0, 150.0, f32::NAN),
            None,
            "滑块 NaN"
        );
    }
}
