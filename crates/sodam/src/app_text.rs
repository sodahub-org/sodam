//! 搜索框的按键分发：动作定义、键位绑定、处理器。
//!
//! 走 gpui 的 keymap + action，而不是在 `on_key_down` 里自己判修饰键：
//! 这是 gpui/Zed 的惯用法（见 gpui 自带 `examples/input.rs` 与 `docs/key_dispatch.md`），
//! 好处是每个组合键有精确的修饰键匹配，绑定表也能一处读全。
//! 全部编辑键绑在 `input` 上下文上（见 [`crate::shortcuts::INPUT_CONTEXT`]），
//! 只有搜索框聚焦时才命中，所以不会和绑在 `!input` 上的播放快捷键互相抢键。
//! 唯一的例外是 [`focus_bindings`]：那是「把焦点交给搜索框」的全局键，反过来绑在
//! `!input` 上 —— 已经在框里打字时不该再被它抢走。
//!
//! 状态本身在 [`crate::ui::text_field::TextField`]：这里只负责把动作翻译成状态操作，
//! 以及与系统剪贴板打交道 —— `TextField` 刻意不碰剪贴板，它才能脱离窗口单测。
//!
//! gpui 匹配修饰键是**精确**的：`ctrl-a` 不会命中 `ctrl-shift-a`，所以每个变体都得单独绑一条。

use crate::app::{Nav, Root};
use crate::shortcuts::{context_predicate, load_binding, GLOBAL_CONTEXT, INPUT_CONTEXT};
use crate::ui::text_field::{Direction, Edge, TextField, Unit};
use std::rc::Rc;

use gpui::{
    actions, Action, App, ClipboardItem, ClipboardKind, Context, KeyBinding,
    KeyBindingContextPredicate, Window,
};

actions!(
    text_input,
    [
        Backspace,
        Delete,
        DeleteWordBackward,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Submit,
        Cancel,
        FocusSearch
    ]
);

/// 加载一条键位。`KeyBinding::load` 从 `cx` 里的 gpui 平台信息取 OS 来解析 `secondary-`
/// （macOS 是 ⌘，其它平台是 Ctrl），也能吃设置里存下来的动态串；解析失败记日志跳过，
/// 不在重建 keymap 的时候 panic。
fn bind<A: Action>(
    cx: &App,
    bindings: &mut Vec<KeyBinding>,
    source: &str,
    action: A,
    context: &Rc<KeyBindingContextPredicate>,
) {
    if let Some(binding) = load_binding(cx, source, Box::new(action), Some(context.clone())) {
        bindings.push(binding);
    }
}

/// 搜索框的全部键位绑定。
///
/// [`crate::shortcuts::apply`] 每次重建 keymap（`clear_key_bindings` 是整表擦除，
/// gpui 没有按作用域清除的 API）之后都必须把这份重新绑上，否则编辑键会静默失效。
pub fn bindings(cx: &App) -> Vec<KeyBinding> {
    let Some(context) = context_predicate(INPUT_CONTEXT) else {
        return Vec::new();
    };
    let mut bindings = Vec::new();
    bind(cx, &mut bindings, "backspace", Backspace, &context);
    bind(cx, &mut bindings, "delete", Delete, &context);
    bind(cx, &mut bindings, "left", Left, &context);
    bind(cx, &mut bindings, "right", Right, &context);
    bind(cx, &mut bindings, "home", Home, &context);
    bind(cx, &mut bindings, "end", End, &context);
    bind(cx, &mut bindings, "enter", Submit, &context);
    bind(cx, &mut bindings, "escape", Cancel, &context);
    // Shift 扩选与移动键一一对应，语义是「锚点不动、活动端走」。
    bind(cx, &mut bindings, "shift-left", SelectLeft, &context);
    bind(cx, &mut bindings, "shift-right", SelectRight, &context);
    bind(cx, &mut bindings, "shift-home", SelectHome, &context);
    bind(cx, &mut bindings, "shift-end", SelectEnd, &context);
    // 全选与剪贴板：`secondary-` 由 `load_binding` 按平台解析。
    bind(cx, &mut bindings, "secondary-a", SelectAll, &context);
    bind(cx, &mut bindings, "secondary-c", Copy, &context);
    bind(cx, &mut bindings, "secondary-x", Cut, &context);
    bind(cx, &mut bindings, "secondary-v", Paste, &context);
    bind(cx, &mut bindings, "secondary-z", Undo, &context);
    bind(cx, &mut bindings, "secondary-shift-z", Redo, &context);
    if cfg!(target_os = "macos") {
        // macOS 的惯例：`⌥←/→` 按词移动，`⌘←/→` 是行首/行尾（与 shortcuts.rs 顶部注释里
        // 「不把 ⌘←/⌘→ 用作播放键」的理由一致），`⌥退格` 删一个词。
        bind(cx, &mut bindings, "alt-left", WordLeft, &context);
        bind(cx, &mut bindings, "alt-right", WordRight, &context);
        bind(
            cx,
            &mut bindings,
            "alt-backspace",
            DeleteWordBackward,
            &context,
        );
        bind(cx, &mut bindings, "cmd-left", Home, &context);
        bind(cx, &mut bindings, "cmd-right", End, &context);
        bind(
            cx,
            &mut bindings,
            "alt-shift-left",
            SelectWordLeft,
            &context,
        );
        bind(
            cx,
            &mut bindings,
            "alt-shift-right",
            SelectWordRight,
            &context,
        );
        bind(cx, &mut bindings, "cmd-shift-left", SelectHome, &context);
        bind(cx, &mut bindings, "cmd-shift-right", SelectEnd, &context);
    } else {
        bind(cx, &mut bindings, "ctrl-left", WordLeft, &context);
        bind(cx, &mut bindings, "ctrl-right", WordRight, &context);
        bind(
            cx,
            &mut bindings,
            "ctrl-backspace",
            DeleteWordBackward,
            &context,
        );
        bind(
            cx,
            &mut bindings,
            "ctrl-shift-left",
            SelectWordLeft,
            &context,
        );
        bind(
            cx,
            &mut bindings,
            "ctrl-shift-right",
            SelectWordRight,
            &context,
        );
        // Windows/Linux 的第二个重做键（`Ctrl+Y`）；macOS 只有 `⌘⇧Z`。
        bind(cx, &mut bindings, "ctrl-y", Redo, &context);
    }
    bindings
}

/// 「聚焦搜索框」的固定绑定（不可在设置页重绑，见 `shortcuts::reserved_feature`）。
///
/// 固定绑定同样经 `load_binding`，`secondary-` 不用分平台写两条。
/// [`crate::shortcuts::apply`] 重建 keymap 之后必须一起重发，理由同 [`bindings()`]。
pub fn focus_bindings(cx: &App) -> Vec<KeyBinding> {
    let Some(context) = context_predicate(GLOBAL_CONTEXT) else {
        return Vec::new();
    };
    load_binding(
        cx,
        crate::shortcuts::FOCUS_SEARCH_SOURCE,
        Box::new(FocusSearch),
        Some(context),
    )
    .into_iter()
    .collect()
}

impl Root {
    /// 改一处文本状态：先开撤销事务，真有变化才通知重绘。
    ///
    /// 事务的边界就放在这个唯一的收口处：`begin_edit` 记下改动之前的完整状态，`end_edit`
    /// 按类别决定并入上一条还是新开一条。只动光标不动文本的按键（方向键、Shift 扩选）
    /// 会被 `end_edit` 整条丢弃，不会污染撤销历史。
    ///
    /// #321：焦点在哪个输入框就改哪一份（搜索框或签名服务表单的两个输入），
    /// 动作本身不区分来源。表单输入不做横向滚动，也就不需要收光标进视图。
    fn edit_text(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut TextField) -> bool,
    ) {
        let search_slot = self.focused_input_slot(window) == Some(crate::app::InputSlot::Search);
        let now = self.search_edit_time();
        let Some(field) = self.focused_input_field(window) else {
            return;
        };
        field.begin_edit();
        let changed = edit(field);
        field.end_edit(now);
        if changed {
            if search_slot {
                self.search_fit_caret_in_view(window);
            }
            cx.notify();
        }
    }

    /// 撤销与重做不走 `edit_text`：要恢复哪一份快照由状态层自己决定，不需要再开事务。
    pub(crate) fn text_undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        let search_slot = self.focused_input_slot(window) == Some(crate::app::InputSlot::Search);
        let Some(field) = self.focused_input_field(window) else {
            return;
        };
        if field.undo() {
            if search_slot {
                self.search_fit_caret_in_view(window);
            }
            cx.notify();
        }
    }

    pub(crate) fn text_redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        let search_slot = self.focused_input_slot(window) == Some(crate::app::InputSlot::Search);
        let Some(field) = self.focused_input_field(window) else {
            return;
        };
        if field.redo() {
            if search_slot {
                self.search_fit_caret_in_view(window);
            }
            cx.notify();
        }
    }

    pub(crate) fn text_backspace(
        &mut self,
        _: &Backspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.delete(Direction::Backward, Unit::Char)
        });
    }

    pub(crate) fn text_delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_text(window, cx, |field| {
            field.delete(Direction::Forward, Unit::Char)
        });
    }

    pub(crate) fn text_delete_word_backward(
        &mut self,
        _: &DeleteWordBackward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.delete(Direction::Backward, Unit::Word)
        });
    }

    pub(crate) fn text_left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_text(window, cx, |field| {
            field.move_caret(Direction::Backward, Unit::Char)
        });
    }

    pub(crate) fn text_right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_text(window, cx, |field| {
            field.move_caret(Direction::Forward, Unit::Char)
        });
    }

    pub(crate) fn text_word_left(
        &mut self,
        _: &WordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.move_caret(Direction::Backward, Unit::Word)
        });
    }

    pub(crate) fn text_word_right(
        &mut self,
        _: &WordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.move_caret(Direction::Forward, Unit::Word)
        });
    }

    pub(crate) fn text_select_left(
        &mut self,
        _: &SelectLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.extend_selection(Direction::Backward, Unit::Char)
        });
    }

    pub(crate) fn text_select_right(
        &mut self,
        _: &SelectRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.extend_selection(Direction::Forward, Unit::Char)
        });
    }

    pub(crate) fn text_select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.extend_selection(Direction::Backward, Unit::Word)
        });
    }

    pub(crate) fn text_select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| {
            field.extend_selection(Direction::Forward, Unit::Word)
        });
    }

    pub(crate) fn text_home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_text(window, cx, |field| field.move_caret_to(Edge::Start));
    }

    pub(crate) fn text_end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_text(window, cx, |field| field.move_caret_to(Edge::End));
    }

    pub(crate) fn text_select_home(
        &mut self,
        _: &SelectHome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| field.extend_to_edge(Edge::Start));
    }

    pub(crate) fn text_select_end(
        &mut self,
        _: &SelectEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| field.extend_to_edge(Edge::End));
    }

    pub(crate) fn text_select_all(
        &mut self,
        _: &SelectAll,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_text(window, cx, |field| field.select_all());
    }

    /// 无选区时什么都不复制：把整串查询悄悄写进剪贴板，用户下次粘贴时会吃个意外。
    ///
    /// 签名 Token 输入框是掩码框（PR #348 四审）：选中能看到的是圆点，复制出去
    /// 的却是原文，等于绕过掩码把凭据送进剪贴板与剪贴板历史——这里直接不复制。
    pub(crate) fn text_copy(&mut self, _: &Copy, window: &mut Window, cx: &mut Context<Self>) {
        if self.focused_input_slot(window) == Some(crate::app::InputSlot::SignerToken) {
            return;
        }
        let Some(selected) = self
            .focused_input_field(window)
            .map(|field| field.selected_text())
        else {
            return;
        };
        if selected.is_empty() {
            return;
        }
        cx.write_clipboard(ClipboardKind::Standard, ClipboardItem::new_string(selected));
    }

    pub(crate) fn text_cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        // 掩码框不剪切：剪切会把原文放进剪贴板（PR #348 四审）。要改就直接
        // 选中后倒退删除。
        if self.focused_input_slot(window) == Some(crate::app::InputSlot::SignerToken) {
            return;
        }
        let selected = self.focused_input_field(window).map(|f| f.selected_text());
        let Some(selected) = selected else {
            return;
        };
        if selected.is_empty() {
            return;
        }
        cx.write_clipboard(ClipboardKind::Standard, ClipboardItem::new_string(selected));
        // 有选区时 delete 走「删掉整段」那条分支，两个方向等价。
        self.edit_text(window, cx, |field| {
            field.delete(Direction::Backward, Unit::Char)
        });
    }

    pub(crate) fn text_paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx
            .read_clipboard(ClipboardKind::Standard)
            .and_then(|item| item.text())
        else {
            return;
        };
        self.edit_text(window, cx, |field| field.paste(&text));
    }

    /// Enter：搜索框提交搜索；签名服务表单提交「添加服务」（#321）。
    pub(crate) fn text_submit(&mut self, _: &Submit, _window: &mut Window, cx: &mut Context<Self>) {
        if self.signer_input_focused(_window) {
            self.submit_signer_form(cx);
            return;
        }
        self.run_search(cx);
    }

    /// Esc 的三级优先：先撤 IME 组合，再折叠选区，最后才清空整串（三者都不夺焦点）。
    ///
    /// 签名服务表单（#321）：同样三级处理，整串已空时收起面板交回焦点。
    pub(crate) fn text_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.signer_input_focused(window) {
            let now = self.search_edit_time();
            let Some(field) = self.focused_input_field(window) else {
                return;
            };
            if field.clear_marked() {
                cx.notify();
                return;
            }
            if field.collapse_selection() {
                cx.notify();
                return;
            }
            if !field.is_empty() {
                field.begin_edit();
                field.clear();
                field.end_edit(now);
                cx.notify();
                return;
            }
            self.settings_signers_open = false;
            window.focus(&self.workspace_focus, cx);
            cx.notify();
            return;
        }
        if self.search_field.clear_marked() {
            cx.notify();
            return;
        }
        if self.search_field.collapse_selection() {
            cx.notify();
            return;
        }
        self.edit_text(window, cx, |field| field.clear());
    }

    /// `Ctrl+F` / `⌘F`：切到搜索页，并把焦点交给搜索框。
    ///
    /// 焦点不在这里直接落。从别的页过来时，搜索框是**下一帧**才进 dispatch tree 的
    /// （`track_focus` 在渲染时才登记），此刻 `window.focus` 只能记下 id，`input` 上下文
    /// 要等树里有这个节点才组得出来。所以只置标记，由 `Root::render` 开头那处去 focus ——
    /// 那里已经是本仓库验证过的时序（没有元素聚焦时收回 `workspace_focus`）。
    pub(crate) fn focus_search(
        &mut self,
        _: &FocusSearch,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 走统一页面切换：状态行、录制态这些「页内残留」都由 `on_nav_changed` 收走。
        self.set_nav(Nav::Search, cx);
        self.search_focus_pending = true;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `secondary-` 必须按宿主 OS 落到主修饰键上，不能原样留成死绑定。
    fn assert_secondary_resolves_per_platform(keystroke: &gpui::Keystroke, label: &str) {
        let modifiers = &keystroke.modifiers;
        if cfg!(target_os = "macos") {
            assert!(
                modifiers.platform,
                "{label} 的 secondary 在 macOS 应解析成 ⌘"
            );
            assert!(!modifiers.control, "{label} 的 secondary 不该同时带 Ctrl");
        } else {
            assert!(modifiers.control, "{label} 的 secondary 应解析成 Ctrl");
            assert!(!modifiers.platform, "{label} 的 secondary 不该带主修饰键");
        }
    }

    /// 键串解析不出 keystroke 时，`KeyBinding` 会静默变成死绑定（上下文串才是直接 unwrap 的），
    /// 所以这里数的不是「有没有一条绑定」，而是「它到底带不带一个能按的键」。
    #[test]
    fn focus_binding_resolves_to_a_keystroke() {
        let cx = gpui::TestAppContext::single();
        let bindings = cx.update(|cx| focus_bindings(cx));
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].keystrokes().len(), 1);
        assert_secondary_resolves_per_platform(bindings[0].keystrokes()[0].inner(), "聚焦搜索");
    }

    /// 搜索框整组绑定都要能按；`secondary-*` 还要按平台真的解析成 ⌘ / Ctrl。
    #[test]
    fn search_bindings_resolve_and_secondary_follows_host_os() {
        let cx = gpui::TestAppContext::single();
        let bindings = cx.update(|cx| bindings(cx));
        let expected = if cfg!(target_os = "macos") { 27 } else { 24 };
        assert_eq!(bindings.len(), expected, "搜索框绑定条数不对");
        for binding in &bindings {
            assert_eq!(
                binding.keystrokes().len(),
                1,
                "每条搜索框绑定都应恰好带一个按键"
            );
        }
        let select_all = bindings
            .iter()
            .find(|binding| binding.action().partial_eq(&SelectAll))
            .expect("全选绑定应当在");
        let keystroke = select_all.keystrokes()[0].inner();
        assert_eq!(keystroke.key.as_str(), "a");
        assert_secondary_resolves_per_platform(keystroke, "全选");
        if cfg!(target_os = "macos") {
            let cmd_left = bindings
                .iter()
                .find(|binding| {
                    binding.action().partial_eq(&Home)
                        && binding.keystrokes()[0].inner().key.as_str() == "left"
                })
                .expect("macOS 的 cmd-left 应当绑在 Home 上");
            assert!(cmd_left.keystrokes()[0].inner().modifiers.platform);
        } else {
            let ctrl_y = bindings
                .iter()
                .find(|binding| {
                    binding.action().partial_eq(&Redo)
                        && binding.keystrokes()[0].inner().key.as_str() == "y"
                })
                .expect("非 macOS 的 ctrl-y 应当绑在 Redo 上");
            assert!(ctrl_y.keystrokes()[0].inner().modifiers.control);
        }
    }
}
