//! 播放控制与音量快捷键：`Space` 加一对「上一首 / 下一首」、一对「音量加 / 音量减」，
//! 都可在设置页重绑。默认值按平台成套定义在 `sodam_core::config` 里。
//!
//! 绑定写在 `!input && !capturing && !modal` 上下文上：
//! * `input` —— 搜索框（见 `views::search`），打字时让路；
//! * `capturing` —— 设置页正在录制新组合键，避免按下新键时顺手触发一次动作；
//! * `modal` —— 关窗询问 / 登录弹窗开着时，按键先归弹窗，别漏给底下的播放动作。
//!
//! 系统媒体键（媒体面板 / 播放器控件）走 `media` 模块，和这里共用同一组动作。

use std::rc::Rc;

use gpui::{
    actions, Action, App, Entity, KeyBinding, KeyBindingContextPredicate, Keystroke,
    OperatingSystem,
};

use crate::app::Root;
use sodam_core::{
    log_outlet::{log_event, LogLevel, LogTopic},
    Settings,
};

actions!(
    sodam,
    [
        TogglePlayback,
        SongPrevious,
        SongNext,
        VolumeUp,
        VolumeDown,
        DismissModal
    ]
);

/// 音量快捷键每按一次的步长（0.05 = 5%），夹在 0~1 两端不环绕。
///
/// 只约束键盘路径；拖滑条走的是连续比例，没有步长。调完都走 `set_volume`。
pub(crate) const VOLUME_STEP: f32 = 0.05;

/// 文本输入元素挂的 key context。
pub const INPUT_CONTEXT: &str = "input";
/// 设置页录制新快捷键时挂在卡片上的 key context。
pub const CAPTURING_CONTEXT: &str = "capturing";
/// 模态弹窗（关窗询问、登录二维码）挂的 key context。
///
/// 它同时干两件事：把 Esc/Enter 收到弹窗自己身上，以及把全局播放快捷键挡在门外
/// （见 [`GLOBAL_CONTEXT`] 里的 `!modal`）。弹窗盖住整个窗口时，底下那层不该还能用。
pub const MODAL_CONTEXT: &str = "modal";
/// 窗口根元素挂的基础上下文。
///
/// 必须有它：gpui 的上下文谓词在**空**上下文栈上恒为 false（`eval_inner` 里
/// `contexts.last()` 为空就直接返回 false），所以带谓词的绑定在「没有元素聚焦」
/// 时根本匹配不上。根元素挂上基础上下文后，栈至少有一层。
pub const BASE_CONTEXT: &str = "workspace";

/// 播放动作与「聚焦搜索框」共同的生效条件。
///
/// 名字不叫播放专用：`app_text::focus_bindings()` 也用它 —— 那是个全局键，
/// 同样不该在打字或录制快捷键时冒出来。
pub(crate) const GLOBAL_CONTEXT: &str = "workspace && !input && !capturing && !modal";

/// 「聚焦搜索框」的绑定串（见 `app_text::focus_bindings`）。
///
/// 固定功能，不可重绑。`secondary-` 由 gpui 按平台解释成 macOS 的 ⌘ / 其他平台的 Ctrl，
/// 所以要拦哪个键得先把它规范成具体写法，见下面的 `reserved_feature`。
pub const FOCUS_SEARCH_SOURCE: &str = "secondary-f";

/// 五个可重绑的动作：三个播放控制 + 一对音量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Toggle,
    Previous,
    Next,
    VolumeUp,
    VolumeDown,
}

impl Slot {
    /// 五个槽位的固定顺序：设置页行序、冲突遍历都跟它走。
    pub(crate) const ALL: [Self; 5] = [
        Self::Toggle,
        Self::Previous,
        Self::Next,
        Self::VolumeUp,
        Self::VolumeDown,
    ];

    /// 行元素 id 的后缀：gpui 的 `Div::id` 只看传入值，必须每个槽位各不相同。
    pub(crate) fn element_id(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Previous => "previous",
            Self::Next => "next",
            Self::VolumeUp => "volume-up",
            Self::VolumeDown => "volume-down",
        }
    }
}

/// 录制候选键不能生效的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutConflict {
    /// 同一个组合键已经绑给了另一个播放动作。
    Playback(Slot),
    /// macOS 菜单保留键。
    MacosMenu,
    /// 已被应用内固定功能占用（携带该功能名的中文 key）。
    Fixed(&'static str),
}

/// 读取某个动作当前生效的按键（gpui keystroke 写法）。
pub fn keystroke_of(settings: &Settings, slot: Slot) -> &str {
    match slot {
        Slot::Toggle => settings.shortcut_toggle(),
        Slot::Previous => settings.shortcut_previous(),
        Slot::Next => settings.shortcut_next(),
        Slot::VolumeUp => settings.shortcut_volume_up(),
        Slot::VolumeDown => settings.shortcut_volume_down(),
    }
}

/// 某个动作的配置字段（空串 = 用默认值）。
pub fn configured_of(settings: &Settings, slot: Slot) -> &str {
    match slot {
        Slot::Toggle => &settings.shortcut_toggle,
        Slot::Previous => &settings.shortcut_previous,
        Slot::Next => &settings.shortcut_next,
        Slot::VolumeUp => &settings.shortcut_volume_up,
        Slot::VolumeDown => &settings.shortcut_volume_down,
    }
}

/// 把按键写进配置字段。
///
/// 存之前先 trim：`effective_shortcut` 把纯空白当作未设置，若这里留着空格，
/// 「是否显示恢复默认」与「显示的是哪个键」就会各说一套。
pub fn set_keystroke(settings: &mut Settings, slot: Slot, keystroke: String) {
    let keystroke = keystroke.trim().to_string();
    match slot {
        Slot::Toggle => settings.shortcut_toggle = keystroke,
        Slot::Previous => settings.shortcut_previous = keystroke,
        Slot::Next => settings.shortcut_next = keystroke,
        Slot::VolumeUp => settings.shortcut_volume_up = keystroke,
        Slot::VolumeDown => settings.shortcut_volume_down = keystroke,
    }
}

/// 该动作是否被用户改过（改过才显示「恢复默认」）。
pub fn is_customized(settings: &Settings, slot: Slot) -> bool {
    !configured_of(settings, slot).trim().is_empty()
}

/// 把录制到的按键转成规范存储串（全小写、修饰键顺序固定，能被 `Keystroke::parse` 吃回去）。
///
/// 不能用 gpui 的 `to_string()`：那是**显示形式**，与 `Keystroke::parse` 不互逆
/// （单字符会被大写化成 `ctrl-A`，而 parse 把大写读成「带 shift」；macOS 的 control
/// 写成不带连字符的 `^`、主修饰键写成 `⌘`）。旧版直接存 `to_string()`，于是 macOS 上
/// 几乎任何重绑、其他平台上的字母键重绑都会变成永不匹配的死键（#39）。
///
/// 形式本身交给 gpui 的 `unparse`（`cmd` / `super` / `win` 都表示主修饰键），免得我们
/// 自己排一遍修饰键顺序、再和 parse 的实现漂移出只在某个平台生效的写法。
pub fn canonical_keystroke(keystroke: &Keystroke) -> String {
    keystroke.unparse(host_os())
}

#[cfg(target_os = "macos")]
const HOST_OS: OperatingSystem = OperatingSystem::Mac;
#[cfg(target_os = "windows")]
const HOST_OS: OperatingSystem = OperatingSystem::Windows;
#[cfg(target_os = "linux")]
const HOST_OS: OperatingSystem = OperatingSystem::Linux;
#[cfg(target_os = "freebsd")]
const HOST_OS: OperatingSystem = OperatingSystem::FreeBsd;
#[cfg(not(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd"
)))]
compile_error!("sodam 只支持 macOS / Windows / Linux / FreeBSD");

/// 把编译目标映射成 gpui 的 OS 枚举，只用于 `canonical_keystroke` / `is_bindable_source`
/// 这侧的键位解析和规范化；keymap 里的实际绑定由 `KeyBinding::load` 从 `cx` 的运行时
/// 平台信息取 OS。
const fn host_os() -> OperatingSystem {
    HOST_OS
}

/// 这个串能不能当应用内快捷键绑定。
///
/// 三道关：非空、纯 ASCII、每个组合都能被 `Keystroke::parse` 接受。ASCII 这一条专门用来
/// 挡住 `⌘←` / `⊞k` 这种符号形式——它们 parse 不成修饰键，却会被 gpui 当成一个名叫
/// `⌘←` 的键，于是静默永不触发；`KeyBinding::new` 又是在解析失败时 panic 的入口
/// （`keymap/binding.rs` 的文档明写），配置文件用户可以手改，崩在启动上违反
/// AGENTS.md 的「错误不 panic」，所以坏值一律走这里挡掉。
pub fn is_bindable_source(source: &str) -> bool {
    let source = source.trim();
    !source.is_empty()
        && source.is_ascii()
        && source
            .split_whitespace()
            .all(|part| Keystroke::parse_with_os(part, host_os()).is_ok())
}

/// 候选键是否已被应用内某个**固定功能**占用；返回该功能名的中文 key。
///
/// 规范串用 `parse` + `unparse` 现算，不手写 `"cmd-f"` / `"ctrl-f"`：手写就等于自己
/// 再排一遍平台规则，正是 #42 之前那类「只在某个平台生效」的坑。录制界面存的也是
/// `canonical_keystroke` 的产物，两边同一套归一化才比得准。
fn reserved_feature(candidate: &str) -> Option<&'static str> {
    Keystroke::parse_with_os(FOCUS_SEARCH_SOURCE, host_os())
        .ok()
        .filter(|keystroke| canonical_keystroke(keystroke).eq_ignore_ascii_case(candidate))
        .map(|_| "聚焦搜索框")
}

/// macOS 菜单保留键、应用内固定功能：任何槽位都不许绑。
fn reserved_conflict(candidate: &str) -> Option<ShortcutConflict> {
    let candidate = candidate.trim();
    if cfg!(target_os = "macos")
        && matches!(
            candidate.to_ascii_lowercase().as_str(),
            "cmd-q" | "cmd-m" | "cmd-w"
        )
    {
        return Some(ShortcutConflict::MacosMenu);
    }
    // 固定功能先判：两种原因同时命中时，「已被聚焦搜索框占用」才是能照着换键的那句。
    reserved_feature(candidate).map(ShortcutConflict::Fixed)
}

/// `Slot::ALL` 里排在 `slot` 前面、生效键就是这个候选的槽位：靠前的赢。
///
/// 只看 `keystroke_of` 不算对方是否注册：对方被更靠前的槽位挤掉时，那个更靠前的
/// 槽位一定是同一个键，扫描照样命中。
fn earlier_slot_conflict(
    settings: &Settings,
    slot: Slot,
    candidate: &str,
) -> Option<ShortcutConflict> {
    let candidate = candidate.trim();
    Slot::ALL
        .into_iter()
        .take_while(|other| *other != slot)
        .find(|other| keystroke_of(settings, *other).eq_ignore_ascii_case(candidate))
        .map(ShortcutConflict::Playback)
}

/// 检查候选键能否绑到 `slot`：保留键不让绑；`Slot::ALL` 里靠前的槽位占着的键
/// 也不让绑（靠后的自然让路）。比较生效值，忽略大小写和前后空白。
pub fn shortcut_conflict(
    settings: &Settings,
    slot: Slot,
    candidate: &str,
) -> Option<ShortcutConflict> {
    reserved_conflict(candidate).or_else(|| earlier_slot_conflict(settings, slot, candidate))
}

/// 装好动作处理器，并按配置应用一次绑定。启动时调用一次。
pub fn install(cx: &mut App, settings: &Settings, root: Entity<Root>) {
    cx.on_action({
        let root = root.clone();
        move |_: &TogglePlayback, cx: &mut App| {
            root.update(cx, |root, cx| root.toggle_play(cx));
        }
    });
    cx.on_action({
        let root = root.clone();
        move |_: &SongPrevious, cx: &mut App| {
            root.update(cx, |root, cx| root.prev_track(cx));
        }
    });
    cx.on_action({
        let root = root.clone();
        move |_: &SongNext, cx: &mut App| {
            root.update(cx, |root, cx| root.next_track(cx));
        }
    });
    cx.on_action({
        let root = root.clone();
        move |_: &VolumeUp, cx: &mut App| {
            root.update(cx, |root, cx| root.adjust_volume(VOLUME_STEP, cx))
        }
    });
    cx.on_action({
        let root = root.clone();
        move |_: &VolumeDown, cx: &mut App| {
            root.update(cx, |root, cx| root.adjust_volume(-VOLUME_STEP, cx))
        }
    });
    // 弹窗开着时 Esc/Enter 落到这里：收起当前这个模态，别让它把按键漏给底下的界面。
    cx.on_action({
        let root = root.clone();
        move |_: &DismissModal, cx: &mut App| {
            root.update(cx, |root, cx| root.dismiss_modal(cx));
        }
    });

    apply(cx, settings);
}

/// 重新应用全部绑定（设置页改完快捷键后调用）。
///
/// 整表重建而不是增量添加：gpui 的 keymap 是累加的，只加新绑定的话老键位会继续生效。
/// 也正因为 `clear_key_bindings` 是整表擦除（gpui 没有按作用域清除的 API），
/// 搜索框的编辑键位必须在这里一起重发，否则用户重绑一次播放快捷键就把它抹掉了。
pub fn apply(cx: &mut App, settings: &Settings) {
    cx.clear_key_bindings();
    #[cfg(target_os = "macos")]
    cx.bind_keys(crate::menus::window_bindings());
    let text_bindings = crate::app_text::bindings(cx);
    cx.bind_keys(text_bindings);
    let focus_bindings = crate::app_text::focus_bindings(cx);
    cx.bind_keys(focus_bindings);
    let bindings = bindings(settings, cx);
    cx.bind_keys(bindings);
    cx.bind_keys(modal_bindings());
}

/// 弹窗的 Esc/Enter：都收起到当前模态上。
///
/// Esc 是「让我出去」，Enter 走安全项——两个弹窗里都没有破坏性默认动作，
/// 所以 Enter 和 Esc 一样只是把弹窗收掉，不会顺手把「退出应用」点下去。
fn modal_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("escape", DismissModal, Some(MODAL_CONTEXT)),
        KeyBinding::new("enter", DismissModal, Some(MODAL_CONTEXT)),
    ]
}

/// 按配置生成五个动作的绑定。坏值整条跳过，其余照常。
/// 撞车时音量键让路给播放键；播放键之间同键时靠前的保留。
fn bindings(settings: &Settings, cx: &App) -> Vec<KeyBinding> {
    let mut bindings = Vec::with_capacity(Slot::ALL.len());
    let Some(context) = context_predicate(GLOBAL_CONTEXT) else {
        return bindings;
    };
    for slot in Slot::ALL {
        if !matches!(slot_state(settings, slot), SlotState::Active) {
            continue;
        }
        let source = keystroke_of(settings, slot);
        let action: Box<dyn Action> = match slot {
            Slot::Toggle => Box::new(TogglePlayback),
            Slot::Previous => Box::new(SongPrevious),
            Slot::Next => Box::new(SongNext),
            Slot::VolumeUp => Box::new(VolumeUp),
            Slot::VolumeDown => Box::new(VolumeDown),
        };
        push_binding(cx, &mut bindings, context.clone(), source, action);
    }
    bindings
}

/// 槽位当前的状态：注册着 / 撞车让路 / 配置是坏值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotState {
    /// 这个键会进 keymap。
    Active,
    /// 撞上了必然注册的东西（播放键、系统菜单、固定功能），让路了。
    Inactive(ShortcutConflict),
    /// 配置里的串解析不了：不绑，也不崩。
    BadValue,
}

/// 一次算出槽位状态：设置页的行内提示与 [`bindings`] 共用这一份判定。
/// 保留键先拦；然后 `Slot::ALL` 靠前的槽位同键时后面的让路。
pub(crate) fn slot_state(settings: &Settings, slot: Slot) -> SlotState {
    let source = keystroke_of(settings, slot);
    if !is_bindable_source(source) {
        return SlotState::BadValue;
    }
    match reserved_conflict(source).or_else(|| earlier_slot_conflict(settings, slot, source)) {
        Some(conflict) => SlotState::Inactive(conflict),
        None => SlotState::Active,
    }
}

/// 「恢复默认」：先查默认键会不会占住别人，撞了就拒绝（Err）；没撞才清空字段。
///
/// 默认键就是「配置清空后的生效值」。撞车判定跟录制共用 [`shortcut_conflict`]：
/// 已经让路的音量键不会挡住播放键的恢复。
pub fn reset_shortcut(settings: &mut Settings, slot: Slot) -> Result<(), ShortcutConflict> {
    let defaults = Settings::default();
    let default_key = keystroke_of(&defaults, slot);
    match shortcut_conflict(settings, slot, default_key) {
        Some(conflict) => Err(conflict),
        None => {
            set_keystroke(settings, slot, String::new());
            Ok(())
        }
    }
}
/// 解析上下文谓词；固定上下文解析失败只记日志跳过，不 panic。
pub(crate) fn context_predicate(context: &str) -> Option<Rc<KeyBindingContextPredicate>> {
    match KeyBindingContextPredicate::parse(context) {
        Ok(predicate) => Some(Rc::new(predicate)),
        Err(error) => {
            let detail = error.to_string();
            log_event(
                LogLevel::Warn,
                LogTopic::App,
                "key_binding_context_invalid",
                &[("context", context), ("detail", detail.as_str())],
            );
            None
        }
    }
}

/// 加载一条键位；配置串或平台解释失败时记日志跳过，不 panic。
///
/// `KeyBinding::load` 的参数：`use_key_equivalents = false`（和 `KeyBinding::new` 一致），
/// `action_input = None`；`secondary-` 由 `load` 从 `cx` 的平台信息取 OS 来解析
/// （macOS 是 ⌘，其他平台是 Ctrl），和这两个参数无关。
pub(crate) fn load_binding(
    cx: &App,
    source: &str,
    action: Box<dyn Action>,
    context: Option<Rc<KeyBindingContextPredicate>>,
) -> Option<KeyBinding> {
    let source = source.trim();
    match KeyBinding::load(source, action, context, false, None, cx) {
        Ok(binding) => Some(binding),
        Err(error) => {
            let detail = error.to_string();
            log_event(
                LogLevel::Warn,
                LogTopic::App,
                "key_binding_load_failed",
                &[("source", source), ("detail", detail.as_str())],
            );
            None
        }
    }
}

fn push_binding(
    cx: &App,
    bindings: &mut Vec<KeyBinding>,
    context: Rc<KeyBindingContextPredicate>,
    source: &str,
    action: Box<dyn Action>,
) {
    // 动态配置串只能用可失败的 load；失败时由 load_binding 记日志并跳过，不 panic。
    if let Some(binding) = load_binding(cx, source, action, Some(context)) {
        bindings.push(binding);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 动态绑定要经过 App（keymap / 平台 OS）；单测给一个最小测试上下文。
    fn bindings_in_test(settings: &Settings) -> Vec<KeyBinding> {
        let cx = gpui::TestAppContext::single();
        cx.update(|cx| bindings(settings, cx))
    }

    /// 弹窗的 Esc/Enter 必须真的绑到「modal 上下文 + DismissModal」，且键就是 escape/enter。
    #[test]
    fn modal_bindings_target_dismiss_in_modal_context() {
        let expected_context = gpui::KeyBindingContextPredicate::parse(MODAL_CONTEXT).unwrap();
        let bindings = modal_bindings();
        assert_eq!(bindings.len(), 2);
        // 只断「有哪些键」这个集合，不假装守顺序（两条动作/上下文一样，谁先谁后不影响行为）。
        let mut keys: Vec<&str> = bindings
            .iter()
            .map(|binding| binding.keystrokes()[0].inner().key.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["enter", "escape"]);
        for binding in &bindings {
            // 一条绑定只能按一个键：源串写成 "escape enter" 这种组合键是死键，要拦住。
            assert_eq!(binding.keystrokes().len(), 1);
            assert!(
                binding.action().partial_eq(&DismissModal),
                "弹窗键要绑到 DismissModal"
            );
            assert_eq!(
                binding.predicate().as_deref(),
                Some(&expected_context),
                "弹窗键必须在 modal 上下文里"
            );
        }
    }

    /// 规范串必须能被 parse 吃回去，并且再规范化一次不变（幂等）——#39 的锁。
    #[test]
    fn canonical_keystrokes_are_stable_under_the_parser() {
        for source in [
            "space",
            "ctrl-left",
            "cmd-left",
            "secondary-left",
            "ctrl-alt-delete",
            "shift-tab",
            "fn-f12",
            "backspace",
        ] {
            let keystroke = Keystroke::parse_with_os(source, host_os()).unwrap();
            let stored = canonical_keystroke(&keystroke);
            assert!(
                is_bindable_source(&stored),
                "{source} 规范化成 {stored} 后应当可绑定"
            );
            let again = Keystroke::parse_with_os(&stored, host_os()).unwrap();
            assert_eq!(
                canonical_keystroke(&again),
                stored,
                "{source} → {stored} 必须幂等"
            );
        }
    }

    /// 旧 Display 写出的 `ctrl-A` 表示的是「Ctrl+Shift+A」，规范串不会把这件事搞混。
    #[test]
    fn uppercase_letter_means_shift_so_legacy_storage_was_wrong() {
        let plain = Keystroke::parse("ctrl-a").unwrap();
        assert!(!plain.modifiers.shift, "ctrl-a 不该带 shift");
        assert_eq!(canonical_keystroke(&plain), "ctrl-a");

        let legacy = Keystroke::parse("ctrl-A").unwrap();
        assert!(
            legacy.modifiers.shift,
            "旧 Display 的大写字母会被读成 shift"
        );
        assert_eq!(canonical_keystroke(&legacy), "ctrl-shift-a");
    }

    /// 符号形式（旧版在 macOS / Windows 上存下来的样子）不可绑定，也不该进 keymap。
    #[test]
    fn symbol_forms_are_rejected() {
        assert!(!is_bindable_source("^←"));
        assert!(!is_bindable_source("⌘←"));
        assert!(!is_bindable_source("⊞k"));
        assert!(!is_bindable_source("   "), "空白等于未设置");
        assert!(!is_bindable_source(""));
        assert!(is_bindable_source("ctrl-a"));
        assert!(is_bindable_source("secondary-left"));
    }

    /// 一条坏值只作废它自己：另外四个动作照常绑上，且全程不 panic。
    #[test]
    fn one_bad_value_drops_only_its_own_binding() {
        let settings = Settings {
            shortcut_toggle: String::new(),
            shortcut_previous: "⌘←".into(),
            shortcut_next: String::new(),
            ..Default::default()
        };
        assert_eq!(
            bindings_in_test(&settings).len(),
            4,
            "坏掉的上一首被跳过，其余四个动作仍在"
        );
    }

    /// 坏值、撞车、正常三种槽位共存：坏值不绑、撞车的让路、好的照常注册。
    #[test]
    fn bindings_skip_bad_conflicted_and_keep_the_rest() {
        // 播放/暂停用默认 space；音量加填成 space 撞它；另外三个填坏值。
        let mixed = Settings {
            shortcut_previous: "^←".into(),
            shortcut_next: "⊞".into(),
            shortcut_volume_up: "space".into(),
            shortcut_volume_down: "⌘↓".into(),
            ..Default::default()
        };
        assert_eq!(
            bindings_in_test(&mixed).len(),
            1,
            "只绑了撞不上车的那个（播放/暂停）"
        );
        assert_eq!(
            slot_state(&mixed, Slot::VolumeUp),
            SlotState::Inactive(ShortcutConflict::Playback(Slot::Toggle)),
            "音量加撞的是默认 space，走的是撞车路径不是坏值路径"
        );
        assert!(matches!(
            slot_state(&mixed, Slot::VolumeDown),
            SlotState::BadValue
        ));
    }

    fn settings_with(previous: &str, next: &str) -> Settings {
        Settings {
            shortcut_previous: previous.to_owned(),
            shortcut_next: next.to_owned(),
            ..Settings::default()
        }
    }

    /// 播放键之间：靠前的槽位占着键时，后面的重绑要拒；靠前的拿后面的键不拒（后面的让路）。
    #[test]
    fn earlier_playback_slot_keeps_its_key() {
        // alt-left/right 在任何平台都不是音量默认键，碰不到槽位外的干扰。
        let settings = settings_with("alt-left", "alt-right");
        assert_eq!(
            shortcut_conflict(&settings, Slot::Next, "ALT-LEFT"),
            Some(ShortcutConflict::Playback(Slot::Previous))
        );
        // 播放/暂停在最前：拿下一首的键不报冲突，绑完下一首让路。
        assert_eq!(
            shortcut_conflict(&settings, Slot::Toggle, "alt-right"),
            None
        );
        assert_eq!(
            shortcut_conflict(&settings, Slot::Toggle, "alt-space"),
            None
        );
    }

    #[test]
    fn defaults_participate_in_conflict_detection() {
        let settings = Settings::default();
        let slot = if settings.shortcut_toggle() == settings.shortcut_previous() {
            Slot::Next
        } else {
            Slot::Previous
        };
        assert_eq!(
            shortcut_conflict(&settings, slot, settings.shortcut_toggle()),
            Some(ShortcutConflict::Playback(Slot::Toggle))
        );
    }

    #[test]
    fn same_slot_can_be_recorded_again() {
        // 拿这个槽位自己的当前值重录：同槽位不该跟自己撞。
        let settings = settings_with("alt-k", "");
        assert_eq!(shortcut_conflict(&settings, Slot::Previous, "alt-k"), None);
    }

    /// 顺序规则：播放键在前，音量键在后。播放键拿音量键不报冲突（音量让路）；
    /// 音量键拿播放键要拒；音量键之间同键时靠前的音量加赢。
    #[test]
    fn volume_slots_yield_to_playback_slots() {
        let settings = Settings::default();
        // 生效值直接从 Settings 拿，不抄平台分支——改默认键时测试跟着走。
        let volume_up_default = settings.shortcut_volume_up();
        let volume_down_default = settings.shortcut_volume_down();
        assert_eq!(
            shortcut_conflict(&settings, Slot::Previous, volume_up_default),
            None
        );
        assert_eq!(
            shortcut_conflict(&settings, Slot::VolumeUp, "space"),
            Some(ShortcutConflict::Playback(Slot::Toggle))
        );
        // 音量键同键：靠前的音量加赢，音量减拿这个键被拒；反过来音量加拿音量减的键不拒。
        assert_eq!(
            shortcut_conflict(&settings, Slot::VolumeDown, volume_up_default),
            Some(ShortcutConflict::Playback(Slot::VolumeUp))
        );
        assert_eq!(
            shortcut_conflict(&settings, Slot::VolumeUp, volume_down_default),
            None
        );
        // 没人占用的键照常可绑。
        assert_eq!(shortcut_conflict(&settings, Slot::VolumeUp, "alt-k"), None);
        assert!(matches!(
            slot_state(&settings, Slot::VolumeUp),
            SlotState::Active
        ));
        assert!(matches!(
            slot_state(&settings, Slot::VolumeDown),
            SlotState::Active
        ));
        // 坏值（符号形式）不算可注册。
        let bad = Settings {
            shortcut_volume_up: "⌘↑".into(),
            ..Default::default()
        };
        assert!(!matches!(
            slot_state(&bad, Slot::VolumeUp),
            SlotState::Active
        ));
        assert!(matches!(
            slot_state(&bad, Slot::VolumeDown),
            SlotState::Active
        ));
        // 升级场景：老配置把上一首自绑成「音量加的默认键」，音量加让路（跨平台成立）。
        let upgraded = Settings {
            shortcut_previous: settings.shortcut_volume_up().to_string(),
            ..Default::default()
        };
        assert!(
            !matches!(slot_state(&upgraded, Slot::VolumeUp), SlotState::Active),
            "上一首占了音量加的默认键，音量加不注册"
        );
        assert!(matches!(
            slot_state(&upgraded, Slot::VolumeDown),
            SlotState::Active
        ));
    }

    /// 撞车时让路的永远是音量键：播放键保留在 keymap 里，音量键不进。
    #[test]
    fn playback_keeps_its_binding_when_volume_default_is_taken() {
        let defaults = Settings::default();
        let settings = Settings {
            shortcut_previous: defaults.shortcut_volume_up().to_string(),
            ..Default::default()
        };
        assert!(matches!(
            slot_state(&settings, Slot::Previous),
            SlotState::Active
        ));
        assert!(!matches!(
            slot_state(&settings, Slot::VolumeUp),
            SlotState::Active
        ));
        assert_eq!(
            bindings_in_test(&settings).len(),
            Slot::ALL.len() - 1,
            "只少了让路的音量加，其余四个照常注册"
        );
    }

    /// 两个音量键填成同一个键：音量加优先、音量减让路。
    /// 让路的那一个不能被当成占用去挡别人，也不能两边都哑掉。
    #[test]
    fn duplicated_volume_keys_keep_only_the_first_slot() {
        let defaults = Settings::default();
        let shared = defaults.shortcut_volume_up().to_string();
        let settings = Settings {
            shortcut_volume_down: shared.clone(),
            ..Default::default()
        };
        assert!(matches!(
            slot_state(&settings, Slot::VolumeUp),
            SlotState::Active
        ));
        assert!(!matches!(
            slot_state(&settings, Slot::VolumeDown),
            SlotState::Active
        ));
        assert_eq!(
            bindings_in_test(&settings).len(),
            Slot::ALL.len() - 1,
            "同键时只少一个音量减，其余四个照常注册"
        );
        // 播放键更靠前：拿这个键不报冲突（音量加让路），不是拿让路的音量加去挡。
        assert_eq!(shortcut_conflict(&settings, Slot::Previous, &shared), None);
    }

    /// 手改配置把播放键设成固定功能的键：槽位按被占用显示，不注册。
    #[test]
    fn playback_slot_with_fixed_feature_key_is_inactive() {
        let reserved =
            canonical_keystroke(&Keystroke::parse_with_os(FOCUS_SEARCH_SOURCE, host_os()).unwrap());
        let settings = Settings {
            shortcut_toggle: reserved,
            ..Default::default()
        };
        assert_eq!(
            slot_state(&settings, Slot::Toggle),
            SlotState::Inactive(ShortcutConflict::Fixed("聚焦搜索框"))
        );
        assert_eq!(bindings_in_test(&settings).len(), Slot::ALL.len() - 1);
    }

    /// 手改配置把播放键设成 macOS 菜单键：槽位按被占用显示，不注册。
    #[cfg(target_os = "macos")]
    #[test]
    fn playback_slot_with_macos_menu_key_is_inactive() {
        let settings = Settings {
            shortcut_toggle: "cmd-q".into(),
            ..Default::default()
        };
        assert_eq!(
            slot_state(&settings, Slot::Toggle),
            SlotState::Inactive(ShortcutConflict::MacosMenu)
        );
        assert_eq!(bindings_in_test(&settings).len(), Slot::ALL.len() - 1);
    }

    /// 手改配置把两个播放键写成同一个：靠前的那个注册，后面那个按被占用显示。
    #[test]
    fn duplicated_playback_keys_keep_only_the_first_slot() {
        let settings = settings_with("alt-left", "alt-left");
        assert!(matches!(
            slot_state(&settings, Slot::Toggle),
            SlotState::Active
        ));
        assert!(matches!(
            slot_state(&settings, Slot::Previous),
            SlotState::Active
        ));
        assert_eq!(
            slot_state(&settings, Slot::Next),
            SlotState::Inactive(ShortcutConflict::Playback(Slot::Previous))
        );
        assert_eq!(
            bindings_in_test(&settings).len(),
            Slot::ALL.len() - 1,
            "同键时只少后面那个下一首"
        );
    }

    /// 默认配置下每条绑定绑的都是自己的动作，键也没写反。
    #[test]
    fn default_bindings_map_each_slot_to_its_action() {
        let settings = Settings::default();
        let bindings = bindings_in_test(&settings);
        assert_eq!(bindings.len(), Slot::ALL.len());
        for (binding, slot) in bindings.iter().zip(Slot::ALL) {
            let expected = canonical_keystroke(
                &Keystroke::parse_with_os(keystroke_of(&settings, slot), host_os()).unwrap(),
            );
            assert_eq!(
                canonical_keystroke(binding.keystrokes()[0].inner()),
                expected,
                "{slot:?} 的键不对"
            );
            let action = binding.action();
            let matches_action = match slot {
                Slot::Toggle => action.partial_eq(&TogglePlayback),
                Slot::Previous => action.partial_eq(&SongPrevious),
                Slot::Next => action.partial_eq(&SongNext),
                Slot::VolumeUp => action.partial_eq(&VolumeUp),
                Slot::VolumeDown => action.partial_eq(&VolumeDown),
            };
            assert!(matches_action, "{slot:?} 绑错动作了");
        }
    }

    /// 让路的音量键不算占用：不挡播放键的恢复默认；音量减让路时，
    /// 拿它的键查音量加，报的是占住它的播放键。
    #[test]
    fn shadowed_volume_key_does_not_block_playback_reset() {
        let defaults = Settings::default();
        let mut settings = Settings {
            shortcut_previous: defaults.shortcut_volume_up().to_string(),
            ..Default::default()
        };
        assert_eq!(reset_shortcut(&mut settings, Slot::Previous), Ok(()));
        assert_eq!(settings.shortcut_previous, "");
        // 上一首回到默认后，音量加的键腾出来了，自然重新生效。
        assert!(matches!(
            slot_state(&settings, Slot::VolumeUp),
            SlotState::Active
        ));

        // 音量减的默认键被上一首占住（音量减让路）：拿这个键查音量加，报的是上一首。
        let shadowed = Settings {
            shortcut_previous: defaults.shortcut_volume_down().to_string(),
            ..Default::default()
        };
        assert_eq!(
            shortcut_conflict(&shadowed, Slot::VolumeUp, defaults.shortcut_volume_down()),
            Some(ShortcutConflict::Playback(Slot::Previous))
        );
    }

    /// 「恢复默认」：默认键被别的动作占着就拒绝（字段不动），没占才清空。
    #[test]
    fn reset_shortcut_rejects_when_default_is_taken() {
        // 撞车：上一首占着音量加的默认键；音量加字段先塞个非默认值，
        // 拒绝后必须原样留着——不然这条用例抓不住「错着清空」。
        let mut taken = Settings {
            shortcut_previous: Settings::default().shortcut_volume_up().to_string(),
            shortcut_volume_up: "alt-up".into(),
            ..Default::default()
        };
        assert_eq!(
            reset_shortcut(&mut taken, Slot::VolumeUp),
            Err(ShortcutConflict::Playback(Slot::Previous))
        );
        assert_eq!(taken.shortcut_volume_up, "alt-up", "撞车时字段不能被清");
        assert_eq!(
            taken.shortcut_previous,
            Settings::default().shortcut_volume_up(),
            "上一首没被动过"
        );

        // 不撞车：清空字段，恢复默认生效。
        let mut free = Settings {
            shortcut_volume_up: "alt-up".into(),
            ..Default::default()
        };
        assert_eq!(reset_shortcut(&mut free, Slot::VolumeUp), Ok(()));
        assert_eq!(free.shortcut_volume_up, "");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_menu_shortcuts_are_reserved() {
        let settings = Settings::default();
        for key in ["cmd-q", "CMD-M", "cmd-w"] {
            assert_eq!(
                shortcut_conflict(&settings, Slot::Toggle, key),
                Some(ShortcutConflict::MacosMenu)
            );
        }
    }

    #[test]
    fn fixed_feature_shortcuts_are_reserved() {
        // 与录制界面同一条归一化路径（parse + unparse）：手写 "ctrl-f" 在 macOS 上就验错了键。
        let reserved =
            canonical_keystroke(&Keystroke::parse_with_os(FOCUS_SEARCH_SOURCE, host_os()).unwrap());
        let upper = reserved.to_uppercase();
        let padded = format!("  {reserved} ");
        let settings = Settings::default();
        for candidate in [reserved.as_str(), upper.as_str(), padded.as_str()] {
            assert_eq!(
                shortcut_conflict(&settings, Slot::Toggle, candidate),
                Some(ShortcutConflict::Fixed("聚焦搜索框")),
                "{candidate} 该被固定功能挡住"
            );
        }
        // 修饰键匹配是精确的：加一个 Shift 就没人占用，照常可绑。
        let shifted = format!("shift-{reserved}");
        assert_eq!(shortcut_conflict(&settings, Slot::Toggle, &shifted), None);
    }
}
