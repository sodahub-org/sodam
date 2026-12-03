//! 设置页的快捷键卡片：展示五个动作的绑定，支持录制新组合键与恢复默认。
//!
//! 录制期间卡片自己带上 `capturing` 上下文（见 `shortcuts`），
//! 这样按下新组合键时不会顺带触发一次播放动作。

use super::*;
use crate::app::ShortcutNote;
use crate::shortcuts::{self, Slot};
use std::sync::atomic::Ordering;

/// 存储串 → 给人看的按键形式。
///
/// 存储与显示是两套东西，这是刻意的：存储串要喂给 `Keystroke::parse`
/// （见 `shortcuts::canonical_keystroke`），显示形式按平台走 —— macOS 用 Apple 顺序的
/// 符号 `⌃⌥⇧⌘` + 键名且不带 `+`，其他平台用 `Ctrl+Alt+Shift+K`。
fn display_keystroke(raw: &str) -> String {
    let mut control = false;
    let mut alt = false;
    let mut shift = false;
    let mut platform = false;
    let mut function = false;
    let mut key = raw.trim();
    for part in raw.split('-') {
        match part {
            "ctrl" | "control" => control = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "fn" | "function" => function = true,
            // secondary 在 macOS 解析成 ⌘、其他平台解析成 Ctrl：显示跟着解析走。
            "secondary" => {
                if cfg!(target_os = "macos") {
                    platform = true;
                } else {
                    control = true;
                }
            }
            "cmd" | "command" | "super" | "win" => platform = true,
            "" => {}
            other => key = other,
        }
    }
    let key = display_key_name(key);
    if cfg!(target_os = "macos") {
        let mut out = String::new();
        if function {
            out.push_str("fn ");
        }
        if control {
            out.push('⌃');
        }
        if alt {
            out.push('⌥');
        }
        if shift {
            out.push('⇧');
        }
        if platform {
            out.push('⌘');
        }
        out.push_str(&key);
        out
    } else {
        let mut parts: Vec<&str> = Vec::with_capacity(5);
        if function {
            parts.push("Fn");
        }
        if control {
            parts.push("Ctrl");
        }
        if alt {
            parts.push("Alt");
        }
        if shift {
            parts.push("Shift");
        }
        if platform {
            parts.push("Win");
        }
        parts.push(&key);
        parts.join("+")
    }
}

/// 键名的人话形式。单字符键按惯例显示大写，但存储串里仍是小写（大写会被 parse 读成 shift）。
fn display_key_name(key: &str) -> String {
    let named = match key {
        "left" => Some("←"),
        "right" => Some("→"),
        "up" => Some("↑"),
        "down" => Some("↓"),
        "space" => Some("Space"),
        "escape" => Some("Esc"),
        "backspace" => Some("Backspace"),
        "delete" => Some("Del"),
        "enter" => Some("Enter"),
        "pageup" => Some("PgUp"),
        "pagedown" => Some("PgDn"),
        _ => None,
    };
    match named {
        Some(name) => name.to_string(),
        None if key.chars().count() == 1 => key.to_uppercase(),
        None => key.to_string(),
    }
}

fn slot_label(root: &Root, slot: Slot) -> &'static str {
    match slot {
        Slot::Toggle => root.tr("播放 / 暂停"),
        Slot::Previous => root.tr("上一首"),
        Slot::Next => root.tr("下一首"),
        Slot::VolumeUp => root.tr("音量加"),
        Slot::VolumeDown => root.tr("音量减"),
    }
}

/// 录制新键 / 恢复默认被拒时的冲突文案（见 [`inactive_message`] 加载期版本）。
fn conflict_message(root: &Root, conflict: shortcuts::ShortcutConflict) -> String {
    match conflict {
        shortcuts::ShortcutConflict::Playback(other) => {
            let label = slot_label(root, other);
            root.localized("该组合键已被「{}」占用", &[label.to_string()])
        }
        shortcuts::ShortcutConflict::MacosMenu => {
            root.localized("该组合键由 macOS 菜单保留，不能绑定", &[])
        }
        shortcuts::ShortcutConflict::Fixed(feature) => {
            let label = root.tr(feature).to_string();
            root.localized("该组合键已用于「{}」，不能绑定", &[label])
        }
    }
}

/// 加载时被让路的键的行内文案：比 [`conflict_message`] 多说一句「现在没生效」，
/// 让用户看得出这一行是哑的。
fn inactive_message(root: &Root, conflict: shortcuts::ShortcutConflict) -> String {
    match conflict {
        shortcuts::ShortcutConflict::Playback(other) => {
            let label = slot_label(root, other);
            root.localized("该组合键已被「{}」占用，现在没生效", &[label.to_string()])
        }
        _ => conflict_message(root, conflict),
    }
}

/// 行上该显示哪条提示（渲染时才翻）：坏值 > 刚发生的拒绝 > 加载期被让路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoteSource {
    /// 刚发生的拒绝（录制撞车、徽标键/坏值被拒、恢复默认被拒）。
    Injected(ShortcutNote),
    /// 配置里的坏值，不绑也不崩。
    BadValue,
    /// 加载时被撞车让路。
    Inactive(shortcuts::ShortcutConflict),
    /// 什么都不提示。
    None,
}

/// 选行内提示：坏值是这一行自身状态，比一条「刚被拒」的原因更该显示；
/// 录制期只给刚发生的那条，否则每按一个键都会跳回加载期的提示。
fn pick_note(
    state: shortcuts::SlotState,
    injected: Option<ShortcutNote>,
    capturing: bool,
) -> NoteSource {
    if capturing {
        return match injected {
            Some(note) => NoteSource::Injected(note),
            None => NoteSource::None,
        };
    }
    if matches!(state, shortcuts::SlotState::BadValue) {
        return NoteSource::BadValue;
    }
    if let Some(note) = injected {
        return NoteSource::Injected(note);
    }
    match state {
        shortcuts::SlotState::Inactive(conflict) => NoteSource::Inactive(conflict),
        _ => NoteSource::None,
    }
}

/// 行内提示的成品句子（按当前语言）。
fn shortcut_note_text(root: &Root, note: ShortcutNote) -> String {
    match note {
        ShortcutNote::Text(key) => root.tr(key).to_string(),
        ShortcutNote::Conflict {
            conflict,
            from_reset,
        } => {
            let message = conflict_message(root, conflict);
            if from_reset {
                root.localized("恢复默认没成功：{}", &[message])
            } else {
                message
            }
        }
    }
}

/// 一次拒绝的落点：行内提示 + 状态行；`announce` 时再弹一条全局 message。
fn reject(root: &mut Root, slot: Slot, note: ShortcutNote, announce: bool) {
    let text = shortcut_note_text(root, note);
    root.shortcut_note = Some((slot, note));
    if announce {
        // 状态行与轻提示共用 `notify_message`：脱敏、去重、时长都在那里。
        root.notify_message(
            crate::ui::message::MessageKind::Warning,
            text,
            Some("shortcut-conflict"),
        );
    } else {
        root.set_status_text(text);
    }
}

/// 一行：动作名 + 当前按键 + 操作按钮。
fn shortcut_row(root: &Root, slot: Slot, cx: &mut Context<Root>) -> AnyElement {
    let capturing = root.shortcut_capture == Some(slot);
    let stored = shortcuts::keystroke_of(&root.settings, slot);
    let current = if capturing {
        root.tr("按下新的组合键…（Esc 取消）").to_string()
    } else {
        display_keystroke(stored)
    };
    let customized = shortcuts::is_customized(&root.settings, slot);
    // 行内提示一直挂在出问题的这一行：状态行几秒就收走，用户回头看设置页时已经不知道
    // 刚才为什么没生效。优先级：坏值 > 刚发生的拒绝 > 加载期被让路（坏值是这一行自身状态）。
    let state = shortcuts::slot_state(&root.settings, slot);
    let injected = root
        .shortcut_note
        .as_ref()
        .filter(|(note_slot, _)| *note_slot == slot)
        .map(|(_, note)| *note);
    let note: Option<String> = match pick_note(state, injected, capturing) {
        NoteSource::Injected(note) => Some(shortcut_note_text(root, note)),
        NoteSource::BadValue => Some(root.tr("这一行的按键无法解析，未生效").to_string()),
        NoteSource::Inactive(conflict) => Some(inactive_message(root, conflict)),
        NoteSource::None => None,
    };
    let slot_key = slot.element_id();

    let action_button = |id: String, label: &'static str, primary: bool| {
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .h(px(28.0))
            .px(px(theme::space::SM))
            .rounded(px(theme::radius::ROW))
            .cursor_pointer()
            .text_size(theme::Text::Small.size())
            .text_color(if primary {
                theme::accent()
            } else {
                theme::text_muted()
            })
            .hover(|style| style.bg(theme::surface_hover()))
            .child(label)
    };

    let (button_id, button_label, is_primary) = if capturing {
        (
            format!("shortcut-cancel-{slot_key}"),
            root.tr("取消"),
            false,
        )
    } else {
        (format!("shortcut-start-{slot_key}"), root.tr("重绑"), true)
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::MD))
        .px(px(theme::space::MD))
        .py(px(theme::space::SM))
        .child(
            div()
                .text_size(theme::Text::Body.size())
                .text_color(theme::text())
                .child(slot_label(root, slot)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM))
                .child(
                    div()
                        .min_w(px(96.0))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(theme::Text::Small.size())
                                .text_color(if capturing {
                                    theme::accent()
                                } else {
                                    theme::text_muted()
                                })
                                .child(current),
                        )
                        .children(note.map(|note| {
                            div()
                                .text_size(theme::Text::Tiny.size())
                                .text_color(theme::accent())
                                .child(note)
                        })),
                )
                .child(
                    action_button(button_id, button_label, is_primary).on_click(cx.listener(
                        move |root, _event: &ClickEvent, window, cx| {
                            root.clear_shortcut_note();
                            if capturing {
                                root.shortcut_capture = None;
                            } else {
                                root.shortcut_capture = Some(slot);
                                window.focus(&root.shortcut_focus, cx);
                            }
                            cx.notify();
                        },
                    )),
                )
                .when(customized && !capturing, |this| {
                    this.child(
                        action_button(
                            format!("shortcut-reset-{slot_key}"),
                            root.tr("恢复默认"),
                            false,
                        )
                        .on_click(cx.listener(
                            move |root, _event: &ClickEvent, _window, cx| {
                                root.clear_shortcut_note();
                                // 恢复默认也可能撞车（先前把别的动作绑到了这个默认键上），
                                // 撞了就拒绝并在本行提示；没撞才清空字段。
                                match shortcuts::reset_shortcut(&mut root.settings, slot) {
                                    Err(conflict) => {
                                        // 行上必须点明是「恢复默认」失败：这一行本身往往是好的，
                                        // 只说「被占用」会被读成「这行有问题」，而且提示会一直挂着。
                                        reject(
                                            root,
                                            slot,
                                            ShortcutNote::Conflict {
                                                conflict,
                                                from_reset: true,
                                            },
                                            true,
                                        );
                                        cx.notify();
                                    }
                                    Ok(()) => {
                                        root.shortcuts_dirty.store(true, Ordering::Release);
                                        root.save_settings();
                                        root.set_status_text(
                                            root.localized("快捷键已恢复默认", &[]),
                                        );
                                        cx.notify();
                                    }
                                }
                            },
                        )),
                    )
                }),
        )
        .into_any_element()
}

/// 设置页 → 快捷键板块。
pub(crate) fn section(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let capturing = root.shortcut_capture.is_some();
    // 行序跟 Slot::ALL 走。加一个动作还要同步：Slot::element_id、slot_label、
    // shortcuts.rs 里所有按槽位穷举的 match、config 的字段与默认值、i18n 词条。
    let rows: Vec<AnyElement> = Slot::ALL
        .into_iter()
        .map(|slot| shortcut_row(root, slot, cx))
        .collect();
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .child(
            div()
                .text_size(theme::Text::Large.size())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(root.tr("快捷键")),
        )
        .child(
            div()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_muted())
                .child(if cfg!(target_os = "macos") {
                    // ⌃←/⌃→ 是系统「切换桌面」的默认键，绑了也收不到。
                    root.tr(
                        "播放控制：系统媒体键同样可用；⌃←/⌃→ 被系统占用（切换桌面），别绑这两个",
                    )
                    .to_string()
                } else {
                    root.tr("播放控制：系统媒体键同样可用；这里绑的是应用内快捷键")
                        .to_string()
                }),
        )
        .child(
            div()
                .id("shortcut-card")
                .track_focus(&root.shortcut_focus)
                // 录制期间带上 capturing 上下文，让播放绑定让路（否则按 Space 会顺手切换播放）。
                .when(capturing, |this| {
                    this.key_context(crate::shortcuts::CAPTURING_CONTEXT)
                })
                .on_key_down(cx.listener(|root, event: &KeyDownEvent, _window, cx| {
                    let Some(slot) = root.shortcut_capture else {
                        return;
                    };
                    let keystroke = event.keystroke.clone();
                    root.clear_shortcut_note();
                    // Esc 取消；按住纯修饰键不会走到这里。
                    if keystroke.key == "escape" && keystroke.modifiers.number_of_modifiers() == 0 {
                        root.shortcut_capture = None;
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if keystroke.modifiers.platform && !cfg!(target_os = "macos") {
                        // Windows / Linux 的徽标键归系统（Win+← 是贴边快捷键、Win+↑ 是最小化），
                        // 应用拿不到干净的按键事件，绑上去只会是个永不触发的死键，所以直接拒。
                        reject(
                            root,
                            slot,
                            ShortcutNote::Text("徽标键由系统占用，请换个组合键"),
                            false,
                        );
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    let stored = shortcuts::canonical_keystroke(&keystroke);
                    if let Some(conflict) =
                        shortcuts::shortcut_conflict(&root.settings, slot, &stored)
                    {
                        // 冲突比另外两种拒绝多一层全局 message：它是唯一需要用户立刻换个键的场景。
                        reject(
                            root,
                            slot,
                            ShortcutNote::Conflict {
                                conflict,
                                from_reset: false,
                            },
                            true,
                        );
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    // 录制进来的串已经由 canonical_keystroke 归一化，这里只管绑定和提示。
                    if !shortcuts::is_bindable_source(&stored) {
                        reject(
                            root,
                            slot,
                            ShortcutNote::Text("这个键无法作为快捷键，请换个组合键"),
                            false,
                        );
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    shortcuts::set_keystroke(&mut root.settings, slot, stored);
                    root.shortcut_capture = None;
                    root.shortcuts_dirty.store(true, Ordering::Release);
                    let status = root.localized("快捷键已更新", &[]);
                    root.set_status_text(status.clone());
                    root.push_message_once(
                        crate::ui::message::MessageKind::Success,
                        status.clone(),
                        Some(crate::ui::message::DEFAULT_DURATION),
                        "shortcut-updated",
                    );
                    root.save_settings();
                    cx.stop_propagation();
                    cx.notify();
                }))
                .flex()
                .flex_col()
                .rounded(px(theme::radius::CARD))
                .bg(theme::surface_elevated())
                .border_1()
                .border_color(if capturing {
                    theme::accent()
                } else {
                    theme::border()
                })
                .children(rows),
        )
        .into_any_element()
}

#[cfg(test)]
mod display_tests {
    use super::*;

    /// `secondary` 必须按平台显示成该平台的主修饰键，不能写成符号糊过去。
    #[test]
    fn secondary_shows_as_the_platform_primary_modifier() {
        let shown = display_keystroke("secondary-left");
        if cfg!(target_os = "macos") {
            assert_eq!(shown, "⌘←");
        } else {
            assert_eq!(shown, "Ctrl+←");
        }
    }

    /// 修饰键顺序、键名的人话形式，按平台分两套。
    #[test]
    fn modifier_order_and_key_names() {
        let combo = display_keystroke("ctrl-shift-a");
        if cfg!(target_os = "macos") {
            assert_eq!(combo, "⌃⇧A");
        } else {
            assert_eq!(combo, "Ctrl+Shift+A");
        }
        assert_eq!(display_keystroke("space"), "Space");
        assert_eq!(display_keystroke("escape"), "Esc");
        assert_eq!(display_keystroke("pageup"), "PgUp");
        let win = display_keystroke("win-left");
        if cfg!(target_os = "macos") {
            assert!(win.contains('⌘'), "macOS 上没有徽标键，按 ⌘ 显示：{win}");
        } else {
            assert!(
                win.contains("Win"),
                "Windows / Linux 要看得出是徽标键：{win}"
            );
        }
    }

    /// 旧版存下来的符号形式不绑，界面也不能装成能用：行的判定就靠这个谓词。
    #[test]
    fn legacy_symbol_forms_are_reported_as_unusable() {
        assert!(!shortcuts::is_bindable_source("⌘←"));
        assert!(!shortcuts::is_bindable_source("^←"));
        assert!(!shortcuts::is_bindable_source("⊞k"));
        assert!(shortcuts::is_bindable_source("secondary-left"));
        assert!(shortcuts::is_bindable_source("ctrl-a"));
    }

    /// 行内提示的选择顺序：录制期只给刚发生的那条；坏值 > 刚被拒 > 加载期被让路。
    #[test]
    fn pick_note_prefers_the_right_source() {
        use crate::app::ShortcutNote;
        use crate::shortcuts::{ShortcutConflict, SlotState};

        let inactive = SlotState::Inactive(ShortcutConflict::Playback(Slot::Next));
        let injected = ShortcutNote::Conflict {
            conflict: ShortcutConflict::Playback(Slot::Previous),
            from_reset: false,
        };
        // 录制期：有注入就只显示注入，没注入不显示加载期提示。
        assert_eq!(
            pick_note(inactive, Some(injected), true),
            NoteSource::Injected(injected)
        );
        assert_eq!(pick_note(inactive, None, true), NoteSource::None);
        // 坏值比刚发生的拒绝更该显示。
        assert_eq!(
            pick_note(SlotState::BadValue, Some(injected), false),
            NoteSource::BadValue
        );
        // 刚被拒的行自己是好的：它盖过加载期状态。
        assert_eq!(
            pick_note(SlotState::Active, Some(injected), false),
            NoteSource::Injected(injected)
        );
        assert_eq!(
            pick_note(inactive, Some(injected), false),
            NoteSource::Injected(injected)
        );
        // 没有刚发生的事，才轮到加载期状态。
        assert_eq!(
            pick_note(inactive, None, false),
            NoteSource::Inactive(ShortcutConflict::Playback(Slot::Next))
        );
        assert_eq!(pick_note(SlotState::Active, None, false), NoteSource::None);
    }
}
