//! 应用根视图：状态定义、初始化、输入处理与顶层渲染。

#[path = "app_actions.rs"]
mod actions;
pub(crate) use actions::discover::{Carousel, Feature};
#[path = "app_search.rs"]
mod search_actions;

use crate::loop_probe::LoopProbe;
use futures_lite::StreamExt;
use gpui::prelude::*;
use gpui::{
    div, px, Context, Decorations, EntityInputHandler, FocusHandle, Image, Render, UTF16Selection,
    Window,
};
use sodam_core::{
    config::{CloseAction, EnvCookieFill},
    contributors::ContributorsState,
    cover::{CoverStore, CoverWant, MAX_QUEUE},
    failure::UnplayableTracks,
    library::{RecommendationSource, SceneCard, SearchScope},
    log_outlet::{self, log_event, LogLevel, LogTopic},
    login::{LoginStatus, QrMatrix},
    models::{
        AlbumDetail, ArtistDetail, LyricLine, LyricsKind, PlaylistItem, SceneItem, SearchResults,
        TrackItem,
    },
    prefetch::PrefetchGate,
    queue::Queue,
    quit_gate::{QuitGate, QuitRequest, QUIT_PERSIST_TIMEOUT},
    session::{AccountInfo, Session},
    PlayReporter, PlaybackEngine, Settings,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

gpui::actions!(sodam, [CloseRequested]);

/// 远程读取类失败的统一说法：读不到歌单、收藏、搜索、推荐都是这一句。
pub(crate) const REMOTE_TEXT: &str = "出现了一点问题，检查网络后重试。";
/// 本地保存/写入类失败的统一说法：这类失败和网络无关。
pub(crate) const SAVE_TEXT: &str = "没能保存，检查磁盘空间后重试。";
/// 启动期那次回存失败的说法：和用户刚改的设置无关，得说清。
pub(crate) const STARTUP_SAVE_TEXT: &str =
    "启动时的配置修正没写成功，本次运行照常；检查配置文件能否写入。";
/// 写队列自己没了（起线程失败或线程退出）：跟磁盘无关，别让用户去清磁盘。
pub(crate) const QUEUE_STOPPED_TEXT: &str = "设置没法保存了，重启应用再试。";
/// 既不是网络也不是写入的失败（例如本地编码出错）：不指责任何一方，只说重试。
pub(crate) const RETRY_TEXT: &str = "出现了一点问题，请重试。";

const COVER_MAILBOX_CAPACITY: usize = MAX_QUEUE;

/// 渲染闭包够不到 `Root`，把封面需求丢进这个邮箱；`request` 顺带叫醒消费循环。
pub(crate) struct CoverMailbox {
    inner: Mutex<CoverMailboxInner>,
}

struct CoverMailboxInner {
    queue: VecDeque<String>,
    pending: HashSet<String>,
    dropped: usize,
    wake: futures_channel::mpsc::Sender<()>,
    /// 消费循环已退出只记一次，别让每次推需求都刷一条日志。
    wake_closed_logged: bool,
}

impl CoverMailbox {
    fn new(wake: futures_channel::mpsc::Sender<()>) -> Self {
        Self {
            inner: Mutex::new(CoverMailboxInner {
                queue: VecDeque::new(),
                pending: HashSet::new(),
                dropped: 0,
                wake,
                wake_closed_logged: false,
            }),
        }
    }

    /// 只合并尚未处理的 URL；满时丢最旧，最终下载状态仍由 `CoverStore::want` 定。
    pub(crate) fn request(&self, url: &str) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.pending.contains(url) {
            return;
        }
        if inner.queue.len() >= COVER_MAILBOX_CAPACITY {
            if let Some(evicted) = inner.queue.pop_front() {
                inner.pending.remove(&evicted);
                inner.dropped += 1;
            }
        }
        let url = url.to_string();
        inner.pending.insert(url.clone());
        inner.queue.push_back(url);
        if let Err(error) = inner.wake.try_send(()) {
            // 通道满说明已经有一个叫醒信号在路上，不用管；接收端没了说明消费循环
            // 已经退出，需求只会堆在邮箱里，留一条日志让人能查。
            if error.is_disconnected() && !inner.wake_closed_logged {
                inner.wake_closed_logged = true;
                log_event(LogLevel::Warn, LogTopic::App, "cover_wake_closed", &[]);
            }
        }
    }

    fn take(&self) -> Vec<String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pending.clear();
        inner.queue.drain(..).collect()
    }

    fn take_dropped(&self) -> usize {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut inner.dropped)
    }
}

/// 列表一次渲染的行数上限：GPUI 没有虚拟滚动，一次性布局几百行 + 解码封面
/// 会把主线程顶住；分批渲染 + 「显示更多」是这里最稳的做法。
pub const ROW_BATCH: usize = 40;

/// 逐字高亮最多往前外推多久（秒）。
///
/// 音频线程 100ms 一拍，正常外推不超过 100ms；250ms 是给「快照刚好停住」留的余量——
/// 再多就说明真的卡了，宁可停住也别让亮光跑到声音前面（#80）。
const LYRIC_LOOKAHEAD_SECONDS: f64 = 0.25;

/// 把扫码状态翻成中文短标签（用于「等待扫码 / 已扫码」这类提示）。
pub(crate) fn status_label(status: LoginStatus, language: Language) -> &'static str {
    match status {
        LoginStatus::Waiting => language.text("等待扫码"),
        LoginStatus::Scanned => language.text("已扫码"),
        LoginStatus::Success => language.text("登录成功"),
        LoginStatus::Expired => language.text("已过期"),
        LoginStatus::Failed => language.text("失败"),
    }
}

use crate::ui;
use crate::ui::i18n::{scene_mode_text, Language};
use crate::ui::text_field::TextField;
use crate::ui::theme::{self, ThemeKind};
use crate::views;

/// 左侧导航项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Nav {
    Home,
    Scenes,
    Search,
    Liked,
    Library,
    Artist,
    Album,
    Settings,
    Lyrics,
}

/// 设置页顶部六个分类；只构建当前选中的一栏。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Playback,
    Storage,
    Shortcuts,
    Advanced,
    About,
}

impl SettingsTab {
    /// 顶部分类的固定顺序。
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Playback,
        Self::Storage,
        Self::Shortcuts,
        Self::Advanced,
        Self::About,
    ];

    /// 分类名（也是 i18n key）。
    pub fn label_key(self) -> &'static str {
        match self {
            Self::General => "常规",
            Self::Playback => "播放",
            Self::Storage => "存储",
            Self::Shortcuts => "快捷键",
            Self::Advanced => "高级",
            Self::About => "关于",
        }
    }
}

/// 设置页里当前展开的内联选择行；同一时间最多展开一组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSelect {
    Theme,
    Language,
    CloseAction,
    #[cfg(target_os = "linux")]
    WindowControls,
    Quality,
    AudioRate,
    #[cfg(target_os = "linux")]
    AudioBackend,
}

impl Root {
    /// 侧栏/页面标题用的导航名；听歌模式跟随当前队列来源动态变化。
    pub fn nav_display_label(&self, nav: Nav) -> String {
        let label = match nav {
            Nav::Home => self.tr("发现"),
            Nav::Scenes => self.tr("听歌模式"),
            Nav::Search => self.tr("搜索"),
            Nav::Liked => self.tr("我喜欢的音乐"),
            Nav::Library => self.tr("我的歌单"),
            Nav::Artist => self.tr("音乐人"),
            Nav::Album => self.tr("专辑"),
            Nav::Settings => self.tr("设置"),
            Nav::Lyrics => self.tr("正在播放"),
        };
        if nav != Nav::Scenes {
            return label.to_string();
        }
        let active_origin = self
            .switching_queue
            .clone()
            .unwrap_or_else(|| self.queue_origin.clone());
        let QueueOrigin::FeedMode(kind) = active_origin else {
            return label.to_string();
        };
        let scene_text = self
            .recommendation
            .as_ref()
            .and_then(|source| source.scene.as_ref())
            .filter(|scene| scene.sub_queue_type == kind)
            .map(|scene| self.scene_display_text(&scene.sub_queue_type, &scene.text))
            .or_else(|| {
                self.scenes
                    .iter()
                    .find(|scene| scene.sub_queue_type == kind)
                    .map(|scene| self.scene_display_text(&scene.sub_queue_type, &scene.text))
            });
        scene_text.unwrap_or_else(|| label.to_string())
    }
}

/// 听歌模式页「常用模式」这次请求走到了哪一步。
///
/// 它只管「要不要自动再发一次请求」：失败之后不自动重发，等页面上的重试（#213）。
/// 页面画成什么样只看 `scene_modes_refresh_failed` 和列表本身，不看这个状态——
/// 快照进内存后，状态停在 `Idle` 也照样有整份列表可显示（#394）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SceneModesState {
    /// 还没请求过（新登录、刚进页面）。
    #[default]
    Idle,
    Loading,
    Ready,
    /// 请求失败：页面上能点的内容留着，页头给一颗重试；自动重发就此停住。
    ///
    /// 和 `Ready + refresh_failed` 只差一条：`should_auto_load_scene_page` 用它
    /// 连探索卡的自动加载一起挡住——断网首次进页时卡和模式都失败，别每进一次就打一轮。
    Failed,
}

/// 页面上这排「常用模式」是哪儿来的（#394）。
///
/// 状态机只说请求走到哪一步，这个说此刻显示的内容是谁。请求失败时列表一律留着：
/// 快照、服务端结果、本地两格都是能点的东西，没有理由替用户收走。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SceneModesOrigin {
    /// 什么都没有：初始值，或换号 / 登出后清空。失败不会再把列表收走。
    #[default]
    Empty,
    /// 本地的熟悉 / 新鲜，接口还没回来。
    Seed,
    /// 上次成功结果的盘上快照。
    Snapshot,
    /// 这次请求拿回来的服务端列表。
    Server,
}

/// 登录状态机。
pub enum LoginState {
    /// 还没开始
    Idle,
    /// 正在创建二维码
    Loading,
    /// 二维码已就绪，等待扫码（`status` 是轮询到的最新状态文案）
    Waiting {
        matrix: QrMatrix,
        token: String,
        status: String,
        /// 服务端给的二维码过期时间（Unix 秒；0 = 未知）。
        expires_at: i64,
        /// 服务端要求二次验证（2046）。
        need_second_verify: bool,
        /// 验证窗口走到哪一步了（没试 / 已打开 / 打开失败）。
        verify_window: VerifyWindowState,
    },
    /// 已登录
    LoggedIn(#[allow(dead_code)] AccountInfo),
    /// 出错（可点重试）
    Failed(String),
}

/// 二次验证窗口的状态。分开「打开失败」是为了不让它被当成「已打开」：
/// 失败要一直显示错误文案，也不能每轮轮询都重新开窗。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyWindowState {
    /// 还没尝试打开
    NotRequested,
    /// 窗口已经打开，等用户在里面完成验证
    Opened,
    /// 打开失败过，保留错误文案，等用户重新发起登录
    Failed,
}

/// 这一轮轮询拿到服务端状态后，验证窗口该做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerifyWindowStep {
    /// 需要验证且还没试过：去打开
    Open,
    /// 已经打开过：显示「已打开」，不要重复开
    ShowOpened,
    /// 打开失败过：保留错误文案，不被轮询状态覆盖
    KeepFailed,
    /// 不需要二次验证：按轮询状态推进
    PollStatus,
}

/// 验证窗口的状态流转：纯函数，单测直接钉住（#186）。
pub(crate) fn verify_window_step(
    window: VerifyWindowState,
    need_second_verify: bool,
) -> VerifyWindowStep {
    match (need_second_verify, window) {
        (false, _) => VerifyWindowStep::PollStatus,
        (true, VerifyWindowState::NotRequested) => VerifyWindowStep::Open,
        (true, VerifyWindowState::Opened) => VerifyWindowStep::ShowOpened,
        (true, VerifyWindowState::Failed) => VerifyWindowStep::KeepFailed,
    }
}

/// 把一轮轮询结果落进登录状态：更新「需要验证」标记，并按窗口状态决定文案。
///
/// 打开失败过的窗口保留原来的错误文案——轮询状态可以推进流程，
/// 但不能把用户看到的失败原因顶掉（#186）。
pub(crate) fn apply_verify_window_result(
    window: VerifyWindowState,
    need_second_verify: &mut bool,
    status: &mut String,
    poll_status: String,
    poll_need_second_verify: bool,
    opened_text: &str,
) {
    *need_second_verify = poll_need_second_verify;
    // 打开失败过的窗口：错误文案一直留到流程结束或用户重新发起登录，
    // 哪怕这一轮服务端没再要求二次验证（#186）。
    if window == VerifyWindowState::Failed {
        return;
    }
    match verify_window_step(window, poll_need_second_verify) {
        VerifyWindowStep::Open | VerifyWindowStep::PollStatus => *status = poll_status,
        VerifyWindowStep::ShowOpened => *status = opened_text.to_string(),
        VerifyWindowStep::KeepFailed => {}
    }
}

/// 当前播放队列来源，语义对齐官方 queue metaInfo。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueOrigin {
    None,
    Feed,
    FeedMode(String),
    Radio(String),
    Liked,
    Playlist(String),
    Artist(String),
    Album(String),
    Search,
}

impl QueueOrigin {
    /// 是否为推荐 / 听歌模式这类无限流。
    ///
    /// 这类队列的歌由服务端持续追加，播放模式没有意义：单曲循环会让流停住，
    /// 随机也打不乱服务端的推荐节奏。播放器栏因此隐藏模式按钮。
    pub fn is_feed_like(&self) -> bool {
        matches!(
            self,
            QueueOrigin::Feed | QueueOrigin::FeedMode(_) | QueueOrigin::Radio(_)
        )
    }
}

/// 歌曲右键菜单状态：目标曲目与弹出位置。
pub struct TrackMenu {
    pub track: TrackItem,
    pub position: gpui::Point<gpui::Pixels>,
}

/// 批量升级进度（完成数与总数）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BatchUpgradeProgress {
    pub(crate) done: usize,
    pub(crate) total: usize,
}

/// 关窗询问弹窗的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClosePrompt {
    /// 是否勾选了「记住我的选择」。
    pub(crate) remember: bool,
}

/// Esc/Enter 该收哪个弹窗：两个都开时关窗询问优先（它是关窗动作）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalDismissTarget {
    ClosePrompt,
    LoginModal,
    None,
}

pub(crate) fn modal_dismiss_target(
    close_prompt_open: bool,
    login_modal_open: bool,
) -> ModalDismissTarget {
    if close_prompt_open {
        ModalDismissTarget::ClosePrompt
    } else if login_modal_open {
        ModalDismissTarget::LoginModal
    } else {
        ModalDismissTarget::None
    }
}

/// 设置页行内提示的内容：存「怎么算」，渲染时再按当前语言拼。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutNote {
    /// 一句固定词条（徽标键被系统占用、按键无法绑定）。
    Text(&'static str),
    /// 撞车被拒；`from_reset` = 恢复默认被拒，渲染时加动作前缀。
    Conflict {
        conflict: crate::shortcuts::ShortcutConflict,
        from_reset: bool,
    },
}

/// 仅用于切歌时淡出上一帧的歌词；不再接受滚动、点击或引擎进度更新。
pub(crate) struct OutgoingLyrics {
    pub lines: Arc<Vec<LyricLine>>,
    pub position: f64,
    pub offset: gpui::Pixels,
    pub opacity: f32,
    pub started: std::time::Instant,
}

/// 根视图状态。
pub struct Root {
    pub nav: Nav,
    /// 设置页内容区的滚动句柄：中键拖动时按像素改它的偏移。
    pub settings_scroll: gpui::ScrollHandle,
    /// 搜索页「综合」分组列表的滚动句柄。
    pub search_groups_scroll: gpui::ScrollHandle,
    /// 搜索页「歌曲」列表的滚动句柄（虚拟列表，像素滚动走内部 `base_handle`）。
    pub search_tracks_scroll: gpui::UniformListScrollHandle,
    /// 搜索页「音乐人」列表的滚动句柄。
    pub search_artists_scroll: gpui::ScrollHandle,
    /// 搜索页「专辑」列表的滚动句柄。
    pub search_albums_scroll: gpui::ScrollHandle,
    /// 搜索页「歌单」列表的滚动句柄。
    pub search_playlists_scroll: gpui::ScrollHandle,
    /// 我的歌单卡片网格外层的滚动句柄。
    pub playlist_grid_scroll: gpui::ScrollHandle,
    /// 中键拖动的状态，只算数不碰窗口（见 ui::middle_drag）。
    pub(crate) middle_drag: ui::middle_drag::MiddleDrag,
    /// 中键自动滚动帧循环的上一帧时刻：每帧按它算 dt。没在拖就是 `None`。
    pub(crate) middle_drag_last_frame: Option<std::time::Instant>,
    /// 自绘标题栏拖拽区的按下锚点：按下只记录，移动超过阈值才交给合成器，
    /// 否则合成器会抢走指针，双击最大化收不到第二次按下（见 ui::titlebar）。
    pub(crate) titlebar_anchor: ui::titlebar::DragAnchor,
    /// 页面返回栈；详情页统一使用返回组件。
    pub(crate) nav_history: Vec<Nav>,
    /// 换页计数：`set_nav` / `go_back` 每换一次页面 +1（记在 `on_nav_changed`），
    /// 后台装载回来比一下快照，变了就把结果丢掉。
    ///
    /// 快照取在装载自己那次切页**之后**：装载把界面带到加载页不算用户走开。
    pub(crate) nav_seq: u64,
    pub lyrics_return_nav: Option<Nav>,
    pub theme: ThemeKind,
    pub theme_follows_system: bool,
    pub language: Language,
    pub language_follows_system: bool,
    pub settings: Settings,
    pub session: Option<Session>,
    pub queue: Queue,
    pub queue_origin: QueueOrigin,
    pub playing: bool,
    /// 底部状态行：普通操作反馈的文案与生命周期（渲染见 `ui::status_line`）。
    pub(crate) status_line: ui::status_line::StatusLine,
    /// 全局 message 队列与计时去重集合。
    pub(crate) messages: Vec<ui::message::Message>,
    pub(crate) next_message_id: u64,
    pub(crate) message_timers: HashSet<u64>,
    /// 官方推荐队列分页状态。
    pub recommendation: Option<RecommendationSource>,
    pub loading_recommendation: bool,
    /// 发现页独立浏览用的推荐缓存；浏览发现不替换当前播放队列。
    pub discover_tracks: Arc<Vec<TrackItem>>,
    pub(crate) carousel: Carousel,
    pub discover_source: Option<RecommendationSource>,
    pub loading_discover: bool,
    pub loading_more_discover: bool,
    pub discover_error: Option<String>,
    pub(crate) discover_request_seq: u64,
    /// 推荐队列**首次装载**失败的原因（用户可见的那一句，`None` = 没有失败）。
    ///
    /// 只描述队列本身，不是播放错误：播放错误有自己的 `playback_error`。有值时推荐页
    /// 显示重试入口，而不是退回「正在准备推荐队列…」那个永远转圈的加载态。
    pub recommendation_error: Option<String>,
    /// 点推荐后的整页切换 loading；后台 load-more 不置位。
    ///
    /// **只在用户主动换队列时置位，过期请求不得改写它**：它决定播放页画的是队列切换页
    /// 还是真实内容，属于视图归属的导航状态，不该被一次超时或旧请求回写（#55）。
    pub switching_queue: Option<QueueOrigin>,
    pub switching_label: String,
    /// 第几次换队列：`begin_queue_switch` 与 `abandon_queue_switch` 各自 +1，
    /// 和 `nav_seq` 一样只是个只增的计数。装载回来拿自己那次比一下，对不上就说明
    /// 这次切换已经不归自己了（同源连点也认得出）。
    pub(crate) queue_switch_seq: u64,
    /// 推荐队列请求的序号（装载与分页共用）。
    ///
    /// 发起新请求时递增；整条线作废时也递增——用户自己换了队（`play_from`）、退出登录 /
    /// 换号、或者换到电台 / 歌单 / 听歌模式这类别的源。拿它判断「结果是否过期」，
    /// 所以超时兜底不能动它，否则在途请求回来时会被当成过期结果静默丢弃。
    ///
    /// 装载和分页共用一格，所以推它等于把在飞的分页也一起作废：那一页属于已经被换走的
    /// 源，本来就该丢掉。
    pub(crate) recommendation_request_seq: u64,
    /// 推荐队列「装载」请求序号；与分页序号分开，两者可以同时在途。
    pub(crate) recommendation_load_seq: u64,
    pub(crate) outgoing_lyrics: Option<OutgoingLyrics>,
    /// 以真正展示加载态/歌词的第一帧为起点，切歌取上一帧透明度，不把中间曲突然点亮。
    pub(crate) lyrics_fade_start: Option<std::time::Instant>,
    pub(crate) lyrics_opacity: f32,
    pub(crate) can_seek_lyrics: bool,
    pub lyrics: Arc<Vec<LyricLine>>,
    /// 当前歌词的分类：正常歌词 / 纯音乐（无需歌词）/ 空。
    pub lyrics_kind: LyricsKind,
    pub lyrics_track_id: String,
    pub lyrics_title: String,
    pub lyrics_artist: String,
    pub lyrics_cover: String,
    pub loading_lyrics: bool,
    pub lyrics_error: Option<String>,
    pub lyrics_active: Option<usize>,
    /// 最近一帧的播放位置（秒）；逐字高亮按它决定亮到第几个字。
    ///
    /// 由 `Root::render` 每帧写入，`views::lyrics` 只读。存在这里而不是在渲染函数里
    /// 取快照，是因为渲染路径不应该额外拿锁。
    pub(crate) lyrics_position_seconds: f64,
    /// 上一次从引擎读到播放位置时的「本地时刻」与「读到的那一帧的值」。
    ///
    /// 音频线程每 100ms 才写一次 `position_seconds`，而 UI 以 60fps 重绘。
    /// 直接读快照会让亮光每 100ms 跳一格（肉眼就是“不流畅”）。这里按本地
    /// 单调时钟把两次快照之间的位置线性外推，让高亮连续地走。
    /// `(读到时的 Instant, 读到时的秒数)`。
    pub(crate) lyrics_position_anchor: Option<(std::time::Instant, f64)>,
    /// 逐字高亮样张模式：设置后 `render` 每帧把播放位置固定在这个秒数（#80 的视觉验证）。
    /// 生产环境恒为 `None`。
    pub(crate) lyrics_demo_position: Option<f64>,
    /// 刚恢复播放、还没补过那一拍。`toggle_play` 置位，歌词 ticker 消费，换身份时清掉。
    ///
    /// 不能靠 ticker 轮询 `snapshot.playing` 推出来：连点暂停/播放时，
    /// 两次按下可能落在同一拍之间，ticker 采不到中间那个"暂停"。
    ///
    /// 离开歌词页时不清：标记最坏挂到下一次真恢复播放，多一次 notify。
    pub(crate) lyrics_resume_pending: bool,
    /// 歌词区自己管滚动（外层是普通滚动容器，不是虚拟列表），
    /// 这样长句折行后行高不一致也能正确定位。
    pub lyrics_scroll: gpui::ScrollHandle,
    /// 用户手动滚过歌词后，暂停自动跟随到这个时刻。
    ///
    /// 官方客户端是「滚轮后 5 秒内不跟着进度跳」，这里沿用同一策略，
    /// 否则用户往回翻歌词会被立刻拽回当前句。
    pub lyrics_user_scroll_until: Option<std::time::Instant>,
    /// 等待下一帧补做的歌词对齐（布局未就绪时记下目标句）。
    pub(crate) pending_lyrics_scroll: Option<usize>,
    /// 上一帧歌词排版所用的布局输入（队列抽屉、窗口逻辑尺寸）。
    pub(crate) lyrics_layout_key: Option<(bool, u32, u32)>,
    /// 歌词滚动的过渡动画：`(起点偏移, 终点偏移, 开始时刻)`。
    ///
    /// 直接 `set_offset` 会让整块歌词在换句瞬间瞬移，即便只是挪一行的高度，
    /// 肉眼也会觉得"跳"。这里改成在 ticker 的每一帧里按缓出曲线插值，
    /// 让换句像"滑上去"而不是"闪过去"（官方 CSS 是 `transition: transform .4s ease-out`）。
    pub(crate) lyrics_scroll_tween: Option<(f32, f32, std::time::Instant, std::time::Duration)>,
    /// 当前过渡动画的目标句。用来判断"目标句有没有变"，
    /// 避免每帧重算目标（`bounds_for_item` 含滚动偏移，滚动中每帧都在变）。
    pub(crate) lyrics_scroll_tween_index: Option<usize>,
    /// 防止快速换歌时旧歌词请求回写。
    lyrics_request_seq: u64,
    pub search_field: TextField,
    /// 搜索框文本区的窗口内 bounds：canvas 绘制时回填，鼠标点击定位用。
    pub(crate) search_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 当前鼠标拖拽是否按词扩选（双击起步的拖拽为真；松开鼠标复位）。
    pub(crate) search_drag_by_word: bool,
    /// 撤销合并窗口的单调时钟起点（见 [`Root::search_edit_time`]）。
    search_edit_epoch: std::time::Instant,
    pub search_focus: FocusHandle,
    /// 「按下 Ctrl+F，等搜索框进树之后把焦点给它」的待办标记。
    ///
    /// 只在 `app_text::Root::focus_search` 里置位，在 `Root::render` 开头消费。
    pub(crate) search_focus_pending: bool,
    /// 窗口根元素的焦点。
    ///
    /// 必须有：gpui 的上下文栈取自「聚焦节点到根的路径」，没有聚焦元素时栈是空的，
    /// 带上下文谓词的快捷键绑定（播放三键绑在 `workspace && !input` 上）永远不会匹配。
    /// 所以根元素自己持焦点，点搜索框等元素时焦点自然让出去。
    pub workspace_focus: FocusHandle,
    /// 设置页里的快捷键卡片：录制新组合键时持有焦点，并让播放绑定让路。
    pub shortcut_focus: FocusHandle,
    /// 模态弹窗（关窗询问、登录二维码）的焦点。
    ///
    /// 弹窗一开就把焦点收进来：按键（Esc/Enter）落在弹窗上，全局播放快捷键也被
    /// `!modal` 谓词挡掉；弹窗关掉再把焦点还给根元素，别停在已经不在树里的句柄上。
    pub(crate) modal_focus: FocusHandle,
    /// 弹窗刚打开时置位，渲染收到一次焦点就清掉：只收一次，别每帧硬抢。
    pub(crate) modal_focus_pending: bool,
    /// 正在录制的动作（None = 没在录制）。
    pub shortcut_capture: Option<crate::shortcuts::Slot>,
    /// 当前行的行内提示（录制被拒、恢复默认被拒）：带上槽位，只长在出问题的那一行上。
    /// 存的是「怎么算」而不是算好的句子，渲染时按当前语言拼，切语言不会留下旧句子。
    ///
    /// 清理时机：下一次按键、卡片上的按钮点击、换页。状态行几秒后自己收走，
    /// 行内提示要挂到下一次操作，所以不放进 `status_line`。
    pub shortcut_note: Option<(crate::shortcuts::Slot, ShortcutNote)>,
    /// 快捷键配置有改动，需要重新注册 keymap（由 main 的托盘循环统一应用）。
    pub shortcuts_dirty: Arc<AtomicBool>,
    /// 搜索结果与加载状态。
    pub results: Arc<Vec<TrackItem>>,
    pub search_results: SearchResults,
    pub search_tab: SearchScope,
    pub searching: bool,
    /// 最近一次真正提交搜索的关键词；用于区分“没搜过”和“搜了没结果”。
    pub search_keyword: String,
    /// 听歌模式页：常用模式与探索歌单。
    pub scenes: Arc<Vec<SceneItem>>,
    /// 常用模式自己的状态：请求失败要能停留在页面上，不和探索卡混在一起。
    pub scene_modes_state: SceneModesState,
    /// 这排模式此刻显示的是快照、种子还是服务端结果：失败时决定保不保列表。
    pub(crate) scene_modes_origin: SceneModesOrigin,
    /// 上一次「已经在看旧内容、换新失败」：页头据此亮一颗重试（#394）。
    pub(crate) scene_modes_refresh_failed: bool,
    /// 这排模式是什么时候拿到的（快照的 mtime，或这次服务端结果的时刻）。
    /// 只用来判「要不要再出网」，不参与「显示什么」：过期照样先显示（#394）。
    pub(crate) scene_modes_obtained_at: Option<std::time::SystemTime>,
    /// 启动 / 登录后的快照读盘还在路上：这期间进页先别出网，等读完再定（#394）。
    pub(crate) scene_modes_preload_pending: bool,
    /// 读盘代数：每排一次快照读盘加一，回调只认自己那一号。
    ///
    /// 光比登录身份不够：「清空缓存」之后旧结果照旧装得上，A→B→A 换回来时
    /// 前一次读盘还会把后一次读盘的 pending 清掉。
    pub(crate) scene_modes_preload_seq: u64,
    /// 模式请求序号：登出 / 换号后，在飞的回调按序号丢弃，不能把旧账号的模式写回来。
    scene_modes_seq: u64,
    /// 探索卡请求序号：与模式各记各的，谁先回来谁先落，互不挡住对方。
    scene_cards_seq: u64,
    pub scene_cards: Arc<Vec<SceneCard>>,
    pub loading_scene_cards: bool,
    /// 探索卡最近一次请求失败：卡区不能把「没读成功」说成「暂无探索歌单」。
    pub scene_cards_failed: bool,
    /// 听歌模式页的变高虚拟列表状态；只渲染可视行，避免几十张封面同时布局。
    pub scenes_list: gpui::ListState,
    pub(crate) scene_filter: crate::views::scenes::Filter,
    pub(crate) scene_modes_expanded: bool,
    pub discover_list: gpui::ListState,
    /// 详情页使用独立列表状态，避免页面切换时共享状态导致内容/滚动错乱。
    pub liked_detail_list: gpui::ListState,
    pub library_detail_list: gpui::ListState,
    pub search_playlist_detail_list: gpui::ListState,
    pub artist_detail_list: gpui::ListState,
    pub album_detail_list: gpui::ListState,
    scenes_list_items: usize,
    /// 听歌模式页可用宽度；用于动态计算虚拟网格列数。
    pub scenes_width: Arc<Mutex<f32>>,
    pub scenes_common_columns: usize,
    pub scenes_card_columns: usize,
    /// 我的歌单 / 我喜欢的音乐（进入对应页面时懒加载）。
    pub playlists: Vec<PlaylistItem>,
    pub liked: Arc<Vec<TrackItem>>,
    /// 「我喜欢的音乐」的曲目 id 集合（列表里的爱心状态）。
    pub liked_ids: Arc<HashSet<String>>,
    liked_loading: bool,
    /// 收藏 ids 拉取失败（网络等）：置位后等网络就绪信号自动重试。
    pub liked_ids_failed: bool,
    pub loading_library: bool,
    pub loading_liked: bool,
    pub liked_loaded: bool,
    /// 列表滚动句柄：交给 `uniform_list` 之后，UI 滚动位置由 GPUI 维护，
    /// 同时可用于开发期滚动压测（`SODAM_SCROLL_TEST=1`）。
    pub liked_scroll: gpui::UniformListScrollHandle,
    /// 列表可用宽度（由画布测量）：决定折叠哪些列。
    pub list_width: Arc<Mutex<f32>>,
    /// 队列抽屉的滚动句柄（打开时锚到「正在播放」）。
    pub queue_scroll: gpui::UniformListScrollHandle,
    /// 队列抽屉是否展开。
    pub queue_open: bool,
    pub(crate) settings_writer: sodam_core::settings_writer::SettingsWriter,
    /// 播放栏弹层锚点：触发元素（音质徽章/音量/队列）在窗口里的位置，
    /// 由画布测量，弹层据此精确贴住入口。
    /// 进度条轨道在窗口里的位置（画布测量，鼠标事件据此换算 seek 位置）。
    pub progress_track_bounds: Arc<Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 音量轨道在窗口里的位置（画布测量，鼠标事件据此换算音量）。
    pub volume_track_bounds: Arc<Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 打开中的歌单（点卡片后展示曲目）。
    pub open_playlist: Option<(String, String, Arc<Vec<TrackItem>>)>,
    /// 歌单详情请求在飞，Library 页据此画加载态。
    pub loading_playlist_detail: bool,
    /// 歌单详情请求的代数：关掉详情页就把在飞的那次作废。
    pub playlist_detail_seq: u64,
    /// 搜索结果里的歌单详情；保留在 Search 上下文，不切去「我的歌单」。
    pub search_playlist: Option<(String, String, Arc<Vec<TrackItem>>)>,
    pub loading_search_playlist: bool,
    /// 音乐人 / 专辑详情页。
    pub open_artist: Option<ArtistDetail>,
    pub loading_artist: bool,
    pub loading_artist_tracks: bool,
    pub open_album: Option<AlbumDetail>,
    pub loading_album: bool,
    /// 渲染期收集到的封面需求（虚拟列表只渲染可见行，所以这里排的就是
    /// 「当前真正看得见」的那些封面）。由后台循环消费，新需求会立刻叫醒它。
    pub(crate) cover_mailbox: Arc<CoverMailbox>,
    /// 心跳空闲时的唤醒口；播放或装载状态变化时缩短下一次等待。
    pub(crate) heartbeat_wake_tx: futures_channel::mpsc::Sender<()>,
    /// 真实播放过的曲目 id（最近在后）。用于队列抽屉的「已播放」分区；
    /// 不能用「当前下标之前」来推 —— 那会把跳过的歌也算进去（实测踩过）。
    pub played_history: Vec<String>,
    /// 设置页里的登录 modal 是否展开。
    pub login_modal_open: bool,
    /// 登录流程代数：每发起一轮 `start_login` 就 +1。
    ///
    /// 旧的轮询任务可能还活着（最长 8 分钟），它带回来的过期/失败结论属于上一张码，
    /// 写进新一张码的状态行就是串台（#353）。
    ///
    /// 和 [`Self::auth_epoch`] 不是一回事：那个管"登录身份变没变"，这个管"这是第几张码"。
    pub(crate) login_epoch: u64,
    /// 二维码倒计时的 1 秒计时器是否已经挂上。
    ///
    /// 渲染路径每帧都会问一遍，靠它保证同一时刻只有一个计时器在跑（#353）。
    pub(crate) login_tick_armed: bool,
    /// 倒计时重绘的帧日志计数（`SODAM_FRAME_LOG=1` 时每 60 秒一行）。
    ///
    /// 每秒是不是真的一拍、关掉弹层后停没停，靠这行数说话（#353）。
    pub(crate) login_tick_probe: LoopProbe,
    /// 上一次「过期自动换码」的时刻：30 秒内连着换就停手。
    ///
    /// 服务端连着拒绝新码时，自动换码会变成一路建码，这条用来刹车（#353）。
    pub(crate) login_refreshed_at: Option<std::time::Instant>,
    /// 这一轮弹层里已经自动换过几张码；超过上限就落失败态，交给用户手动续。
    ///
    /// 一张码约 3 分钟，30 秒间隔刹车挡不住「弹层开着走开一晚、一宿换几十张」。
    pub(crate) login_renewals: u8,
    /// 系统托盘是否可用：Linux 由 ksni 的 watcher 回调维护，其它平台恒为 true。
    ///
    /// 「关窗收进托盘」只在真的有托盘可收时才成立。
    pub(crate) tray_available: Arc<AtomicBool>,
    /// 关窗询问弹窗；`Some` 表示正弹着。
    pub(crate) close_prompt: Option<ClosePrompt>,
    /// 队列右键菜单：被点中的行下标与鼠标位置。
    pub queue_menu: Option<(usize, gpui::Point<gpui::Pixels>)>,
    /// 音质菜单锚点：播放条徽章被点中时的鼠标位置（`None` = 菜单关着）。
    pub quality_menu: Option<gpui::Point<gpui::Pixels>>,
    /// 搜索/歌单/我喜欢等歌曲行右键菜单。
    pub track_menu: Option<TrackMenu>,
    /// 播放请求序号：每次 start_track +1。
    ///
    /// 作用：加载是异步的（下载 + 解密），如果用户在 A 加载途中换了 B，
    /// A 完成时必须**作废**，否则会把正在播的 B 顶掉（实测踩过：
    /// B 播一会儿后突然跳回 A，封面也对不上）。
    pub(crate) play_seq: u64,
    /// 播放错误（显示在播放栏：常驻状态条已移除，错误必须有地方可见）。
    pub playback_error: Option<String>,
    /// 播放栏里当前显示的引擎错误原文；只用于清掉自己写的旧引擎提示，
    /// 不误伤同一位置上的播放失败/落闸提示。
    pub(crate) engine_error_shown: Option<String>,
    /// 连续装载失败次数（>=3 就停下，避免无限跳歌）。
    ///
    /// 清零判据是「最近一次成功装载真的播出去若干秒」，不是「此刻有声」：
    /// 见 `AttemptProgress::recovered` 与下面的 `progress_token`。
    pub(crate) consecutive_failures: u32,
    /// 会话内已确认「当前账号放不出来」的曲目集合。
    ///
    /// 只由按曲目类失败写入，账号 id / 会员状态变化即整份作废；不落盘，
    /// 也不参与缓存文件的有效性判断。只回答「要不要再为这首打网络」。
    pub(crate) unplayable: UnplayableTracks,
    /// 「这一轮没有能播的歌了」的常驻文案：`Some` 表示这句话仍挂在常驻错误位。
    ///
    /// 存文案而不只存布尔，是为了条件解除时只撤下自己这一句——期间常驻位可能已经
    /// 被别的错误占用，不能顺手抹掉。
    pub(crate) round_exhausted: Option<String>,
    /// 最近一次**成功装载**交给引擎的序号；任何一次装载失败都把它作废。
    ///
    /// 连败复位只认「这个序号 == 引擎当前快照的 load_seq」，也就是进展必须归属于
    /// 最新那次尝试。没有它，上一首还在放就会把计数每拍清零，封顶永远触发不了。
    pub(crate) progress_token: Option<u64>,
    /// 连败封顶闸门：打开后自动续播（播完切下一首、预取巡检）全部停住，
    /// 直到用户主动播放。只写 `playing = false` 拦不住——引擎仍在出声，
    /// 「已暂停」就成了谎话。
    pub(crate) playback_halted: bool,
    /// 正在预取的曲目 id 集合（多首并行去重；预取结果只写缓存，不改 UI）。
    pub(crate) prefetch_inflight: HashSet<String>,
    /// 预取逐曲冷却表（曲目 id → 最近失败时刻）。
    ///
    /// 只收**非按曲目、非全局**的失败（网络抖动、限流、以及无法归类的错误）：
    /// 60 秒内不再为同一首重排，到期自然过期。按曲目结论进不可播集合（永久拦截），
    /// 全局故障挂 `prefetch_gate`——这张表不承担这两种职责，也不会产生永不过期的条目。
    pub(crate) prefetch_cooldown_since: HashMap<String, std::time::Instant>,
    /// 上次预取巡检时刻；未落闸时每 5s 补一次预取。
    pub(crate) last_prefetch_patrol: std::time::Instant,
    /// 上次问「维护到期没」的时刻；每 60s 问一次，被升级或清理挡住时本轮跳过。
    pub(crate) last_cache_check: std::time::Instant,
    /// 登录凭据代数：重新登录成功、退出登录、账号信息刷新（换号或会员状态变化）时 +1。
    ///
    /// 预取请求可能跨过一次登录变更：它的失败结论属于旧身份（比如旧账号的权益
    /// 结论），回来时不能挂起刚恢复的管线，也不能写回已作废的不可播集合。
    pub(crate) auth_epoch: u64,
    /// 退出登录的落盘还在队列里排着：这段时间里再点登出直接忽略，
    /// 免得连点起两次保存、把状态清理跑两遍（#197）。
    pub(crate) logout_in_flight: bool,
    /// 登出这一路还有几件没走完（落盘后的界面清理、删旧身份快照）：退出闸门等它归零。
    pub(crate) scene_cleanup_pending: Arc<AtomicUsize>,
    /// 预取管线的挂起状态（规则见 `sodam_core::prefetch`）。
    ///
    /// 与 `prefetch_cooldown_since`（逐曲冷却）正交，也与 `playback_halted`（播放落闸）
    /// 是两件事：前者管整条预取管线，后者管自动续播与巡检本身。
    pub(crate) prefetch_gate: PrefetchGate,
    /// 缓存统计快照（音频、封面两棵树的字节 / 文件数 / 歌曲数 / 读没读全）：
    /// 后台扫盘后回填，设置页只读它（渲染路径不做同步 IO）。
    pub(crate) cache_summary: sodam_core::cache::CacheUsageSummary,
    /// 缓存统计重算的发起序号：只让最新一次扫盘的结果落回状态。
    pub(crate) cache_summary_request_seq: u64,
    /// 上次维护的结论（完成时刻 + 当时的占用）：到期判定只做一次比较。
    ///
    /// 启动时从缓存根读回来，每轮维护结束后由后台写回——进程重启不清零，
    /// 也就不会「每次启动 60 秒后必扫一遍」。
    pub(crate) cache_mark: Option<sodam_core::cache::MaintenanceMark>,
    /// 「这一拍该不该清」的判断，连同一笔被挡下来的强制请求。
    ///
    /// 欠账只有 `cache_check` 记：挡路的收尾后不用谁再提醒，下一拍就会补跑。
    pub(crate) cache_check: sodam_core::cache_check::CacheCheck,
    pub(crate) cache_maintenance_running: bool,
    pub(crate) cache_clearing: bool,
    pub(crate) batch_upgrade_target: sodam_core::quality::QualityIntent,
    pub(crate) batch_upgrade_estimate: Option<sodam_core::cache::UpgradeEstimate>,
    /// 预估重算的发起序号：只让最新一次扫盘的结果落回状态。
    pub(crate) batch_upgrade_estimate_request_seq: u64,
    pub(crate) batch_upgrading: bool,
    /// 用户点了「取消」：批量只停在下一首之前，正在下的那一首不打断。
    pub(crate) batch_upgrade_cancel: bool,
    pub(crate) batch_upgrade_progress: BatchUpgradeProgress,
    /// 单曲后台缓存升级尝试记录（避免同一首低档曲目在切歌或重播时反复拉取升级）。
    ///
    /// 跟着身份走：换号后整份作废，同一首同一档位在新账号下重新可试。
    pub(crate) cache_upgrade_attempted: sodam_core::upgrade::UpgradeAttempts,
    /// 正在跑的单曲后台缓存升级任务数，卡并发用（默认上限见 `prefetch_concurrency`）。
    pub(crate) cache_upgrade_running: usize,
    /// 正在删除诊断日志；只用于禁用重复点击，与缓存清理互不影响。
    pub(crate) log_clearing: bool,
    /// 下载完成后交给音频线程的装载序号；避免同一曲目重载/失败时永久 loading。
    pub(crate) pending_engine_load: Option<u64>,
    /// 正在加载（下载/解密）的曲目：非空时播放栏显示 loading，且进度条不可拖。
    pub pending_track: Option<TrackItem>,
    /// 冷启动仅预载的轮次，以及用户在预载期间追加的播放意图。
    pending_preload: Option<(u64, bool)>,
    /// 已处理过的完成事件（曲目结束序号 + 跳转序号）。
    pub(crate) last_finished_seq: u64,
    pub(crate) last_seek_seq: u64,
    /// 已处理过的引擎错误序号；暂停时出现新错误也要把心跳叫到热档。
    pub(crate) last_error_seq: u64,
    /// 拖动进度条时的预览位置（0.0~1.0）：拖动中只改它，松手才真跳。
    pub progress_preview: Option<f32>,
    /// 播放页的封面过渡只保留当前和淡出中的一张已解码图片。
    pub(crate) playback_cover: ui::artwork::PlaybackCover,
    /// 上一次记进日志的主题快照键：渲染路径上的 DEBUG 只在值变化时记一行。
    pub(crate) theme_snapshot_key: Option<String>,
    ambient_transition: theme::AmbientTransition,
    /// 队列快照（含版本号）：避免抽屉每帧深拷贝整条队列。
    pub queue_cache: (u64, Arc<Vec<TrackItem>>),
    /// 封面状态：一条 URL 一份账，缩略图和原图各一格。
    /// 渲染路径只读，下载由后台任务完成后回填。
    pub cover_store: CoverStore,
    /// “其他”里的贡献者墙（contrib.rocks 组合 SVG）：图、在飞、账本一处收拢，
    /// 该不该拉由 `ContributorsState::should_fetch` 一处判定；独立缓存，
    /// 不参与歌曲封面统计。
    pub contributors: ContributorsState<Arc<Image>>,
    /// 设置页当前顶部分类；只构建这一栏的内容。
    pub settings_tab: SettingsTab,
    /// 设置页里展开中的内联选择行（一次只展开一组）。
    pub(crate) settings_select: Option<SettingsSelect>,
    /// 设置页均衡器编辑器是否展开（不持久化）。
    pub(crate) settings_eq_expanded: bool,
    /// 设置页右上「更多」菜单的弹出位置（None = 关着）。
    pub(crate) settings_more_menu: Option<gpui::Point<gpui::Pixels>>,
    /// 签名服务面板展开态（#321）：行默认收起，点「签名服务」行展开。
    pub(crate) settings_signers_open: bool,
    /// 「全部测速」进行中（#321）：期间「全部测速」按钮换成「测速中…」，
    /// 不可重复触发；分波限并发、错峰发起，测完一条回写一条，单行测速靠
    /// `signer_latency` 的在测去重自然互斥。
    pub(crate) signer_bulk_testing: bool,
    /// 测延时结果的会话内缓存（#321）：URL → None=在测 / Some(Ok(毫秒)) / Some(Err(原因))。
    /// 只活在本会话，不落盘；账号/服务列表变化时不清（结果是即时测出的，本来就短命）。
    pub(crate) signer_latency: HashMap<String, Option<Result<u64, String>>>,
    /// 「添加服务」表单的提交代际（#321）：保存成功回调清空表单前先核对代际，
    /// 用户已经开始输下一份草稿时不清掉别人的输入。
    pub(crate) signer_form_seq: u64,
    /// 「添加服务」表单的地址输入框（#321）。与搜索框共用同一套按键动作，
    /// 由焦点决定改哪一份（见 `Root::focused_input_field`）。
    pub signer_url_field: TextField,
    pub(crate) signer_url_focus: gpui::FocusHandle,
    pub(crate) signer_url_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 「添加服务」表单的 token 输入框（#321）。显示与回显一律走掩码，
    /// 真实值只在「添加」时读出写入本地配置，不进日志、状态行或截图。
    pub signer_token_field: TextField,
    pub(crate) signer_token_focus: gpui::FocusHandle,
    pub(crate) signer_token_bounds:
        std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 各列表当前渲染的行数（点「显示更多」时递增）。
    /// 扫码登录状态与轮询中的 token。
    pub login: LoginState,
    pub account: Option<AccountInfo>,
    /// 音频播放引擎（rodio，跑在专属线程上）
    pub engine: PlaybackEngine,
    /// 播放进度 / 时长上报（喂引擎快照，内部异步发请求）。
    pub play_reporter: PlayReporter,
    /// 配置热重载状态机：读盘解析在后台线程，事件回 UI 线程应用（见 main.rs 心跳）。
    pub(crate) config_reload: Arc<Mutex<sodam_core::config_watch::ReloadTracker>>,
    /// 一次配置轮询在途标记：心跳周期短于轮询耗时，防止重叠发起。
    pub(crate) config_poll_busy: bool,
    /// 显式登出后的进程内记号：本次运行里不再用 `SODA_COOKIE` 把身份补回来（#192）。
    /// 扫码登录成功或外部写入非空 Cookie 后清零；重启不保留，启动仍按环境变量走。
    pub(crate) env_cookie_opted_out: bool,
    /// 音量滑条的拖动会话：拖动中不排落盘，停手或松手时补一次；期间外部重载不回弹音量。
    pub(crate) volume_drag: sodam_core::drag_session::DragSession,
    /// 设置页 EQ 响应曲线缓存：按 `(bands, sample_rate)` 缓存 128 个点，避免每帧重算。
    pub(crate) eq_curve_cache: crate::ui::eq::EqCurveCache,
    /// EQ 竖条的拖动会话：拖动中不排落盘，停手或松手时补一次；期间外部重载不回弹曲线。
    pub(crate) eq_drag: sodam_core::drag_session::DragSession,
    /// 正在拖的 EQ 频段（0..10）；拖动中锁定，不随 x 换段。
    pub(crate) eq_drag_band: Option<usize>,
    /// EQ canvas 在窗口里的位置（画布测量，鼠标事件据此换算频段与增益）。
    pub eq_bounds: Arc<Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 按下时捕获的 EQ canvas 位置：拖动中只用它，防滚动 / 窗口 resize 导致映射跳变。
    pub(crate) eq_drag_bounds: Option<gpui::Bounds<gpui::Pixels>>,
    /// 自定义预设列表是否展开（不持久化）。
    pub(crate) eq_custom_list_expanded: bool,
    /// 进度条的拖动会话：只有从进度条上按下的拖动才更新预览，松手提交一次 seek。
    pub(crate) progress_drag: sodam_core::drag_session::DragSession,
    /// 窗口激活状态观察句柄：窗口失焦时收尾滑条拖动。每个新窗口打开时重挂一次。
    /// 只用来保活订阅，不需要读；订阅一掉，失焦回调就没了。
    #[allow(dead_code)]
    pub(crate) activation_sub: Option<gpui::Subscription>,
    /// 主动退出闸门：托盘 / ⌘Q 先等设置写队列刷完再退（#198）。
    pub(crate) quit_gate: QuitGate,
}

/// 一次配置热重载轮询的输入：后台线程按它读盘解析，事件回 UI 线程应用。
pub(crate) struct ConfigPollRequest {
    tracker: Arc<Mutex<sodam_core::config_watch::ReloadTracker>>,
    path: PathBuf,
    current: Settings,
    /// 显式登出后为 `Skip`：热重载跳过 `SODA_COOKIE` 补全（#192）。
    cookie_fill: EnvCookieFill,
}

impl ConfigPollRequest {
    /// 读盘 + 解析（阻塞调用，必须放到后台线程跑，见 #185 约定）。
    ///
    /// 连同发起时的设置快照一起返回：UI 侧要判断轮询往返期间本地是否又有改动，
    /// 避免拿旧快照整份覆盖用户刚保存的新值（#185 审计）。
    pub(crate) fn poll(self) -> (sodam_core::config_watch::ReloadEvent, Settings) {
        let now = std::time::Instant::now();
        let self_write = sodam_core::config::recent_self_write();
        let mut tracker = self.tracker.lock().unwrap_or_else(|err| err.into_inner());
        let event = tracker.poll(&self.path, &self.current, now, self_write, self.cookie_fill);
        (event, self.current)
    }
}

impl Root {
    /// 构造根视图：加载配置、建立会话、恢复播放模式并起心跳。
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::build(cx, Settings::config_path(), PlaybackEngine::with_volume)
    }

    /// 带配置路径与引擎工厂的内部构造。
    pub(crate) fn build(
        cx: &mut Context<Self>,
        config_path: PathBuf,
        make_engine: impl FnOnce(f32) -> PlaybackEngine,
    ) -> Self {
        // 安全加载：坏文件绝不覆盖。备份可用就从备份继续、坏文件改名保留并告诉
        // 用户在哪；否则默认值启动并提示出错的大致位置。恢复编排收在领域层（#185）。
        // 读盘阶段只做内存修正，备份 / 回存 / 隔离改名全部交给写队列在后台做（#191）。
        // `baseline` 是读盘前记的文件指纹：热重载基线和后台回写保护共用这一份。
        let sodam_core::config::StartupLoad {
            settings,
            recovery,
            first_run,
            baseline,
            mut write_back,
        } = sodam_core::config::load_for_startup(&config_path);
        let mut settings = settings.merged_with_env();
        // 归一结果写回 settings；环境变量覆盖只进开流侧全局状态，不写回 config.json。
        sodam_core::audio_config::apply(
            &mut settings.audio_backend,
            &mut settings.audio_sample_rate,
        );
        // 设置页的「详细日志」要覆盖启动就生效：日志出口在 `main` 里已建好，
        // 这里补上开关状态（环境变量那一路已在出口初始化时读过，两者取并集）。
        log_outlet::set_global_detailed(settings.detailed_logs);
        let engine = make_engine(settings.volume);
        engine.set_eq(&settings.eq);
        settings.volume = engine.snapshot().volume;
        // 首次运行要落盘（用户可以直接编辑 config.json 换签名服务 / 钉死设备指纹）。
        // 旧行为保存的是补过环境变量的这份设置；内容交给写队列里的回存，不在 UI 线程写。
        if first_run {
            if let Some(write_back) = write_back.as_mut() {
                write_back.adopt_settings(settings.clone());
            }
        }
        // 一条队列管所有设置落盘：界面线程只管改内存，写盘全在它自己的工作线程上。
        let settings_writer = sodam_core::settings_writer::SettingsWriter::new(config_path);
        // 读盘阶段欠下的修正（隔离坏文件 / 迁移回存 / 刷备份）第一位排进去（#191 / #259）。
        // 以前这一步等首帧后才做，是怕开窗时同步写盘卡住 UI；现在写盘在写线程上，
        // 构造期排进去也不挡开窗，那条时序约束不再需要。
        if let Some(write_back) = write_back {
            settings_writer.persist_startup(write_back);
        }
        let theme_follows_system = ThemeKind::from_key(&settings.theme).is_none();
        let theme = ThemeKind::from_key(&settings.theme)
            .unwrap_or_else(|| theme::theme_from_appearance(cx.window_appearance()));
        theme::set_theme(theme);
        let (language, language_follows_system) = match Language::from_key(&settings.language) {
            Some(Language::System) | None => (Language::system_locale(), true),
            Some(language) => (language, false),
        };
        let session = Session::new(settings.clone());
        // 后面还要用 recovery 判断要不要展示登录提示，先存一份（match 会移动它）。
        let had_startup_recovery = recovery.is_some();
        let status = match recovery {
            Some(sodam_core::config::StartupRecovery::RecoveredFromBackup { bad_path }) => language
                .textf(
                    "配置文件损坏，已从备份恢复；坏文件保留在 {}",
                    &[bad_path.display().to_string()],
                ),
            Some(sodam_core::config::StartupRecovery::FellBackToDefaults { error }) => language
                .textf(
                    "配置文件损坏（{}）：已用默认设置启动，原文件未改动",
                    &[error],
                ),
            None => {
                if settings.is_ready_for_vip() {
                    if language.is_zh() {
                        language
                            .text("已配置登录与签名服务，可以去「搜索」或「推荐」了")
                            .to_string()
                    } else {
                        "Signed in and signer ready. Try Discover or Search.".to_string()
                    }
                } else if language.is_zh() {
                    language.text("还没配好：请在「设置」里填 Cookie 与签名服务地址（或设 SODA_COOKIE / QISHUI_SIGNER_URL）").to_string()
                } else {
                    "Not ready: set Cookie and signer URL in Settings (or use SODA_COOKIE / QISHUI_SIGNER_URL)".to_string()
                }
            }
        };
        // 启动文案是写死的常量，不含接口地址，不需要脱敏；构造期也还没有 `Root`，
        // 直接放进状态行即可，不必绕 `remember_status`。
        let mut status_line = ui::status_line::StatusLine::default();
        status_line.set(status);
        let mut queue = Queue::new(Vec::<TrackItem>::new());
        // 播放模式跨启动保留（设置页没做这一项，按钮在播放栏）。
        queue.mode = settings.play_mode;
        let engine_progress = engine.snapshot();

        let logged_in = !settings.cookie.trim().is_empty();
        let play_reporter = PlayReporter::new(settings.clone());
        let config_reload = {
            let mut tracker = sodam_core::config_watch::ReloadTracker::new();
            // 以读盘前的文件状态作基线：之后的隔离 / 回写不算外部改动，
            // 慢盘上也不会把「正在恢复」误报成配置文件损坏（#191）。
            tracker.acknowledge(baseline);
            Arc::new(Mutex::new(tracker))
        };
        let (cover_wake, mut cover_wake_rx) = futures_channel::mpsc::channel::<()>(1);
        let cover_mailbox = Arc::new(CoverMailbox::new(cover_wake));
        let (heartbeat_wake_tx, heartbeat_wake_rx) = futures_channel::mpsc::channel(1);
        let mut root = Self {
            titlebar_anchor: std::rc::Rc::new(std::cell::Cell::new(None)),
            // 未登录只能待在设置页（登录入口在设置 → 账户）
            nav: if logged_in { Nav::Home } else { Nav::Settings },
            nav_history: Vec::new(),
            nav_seq: 0,
            lyrics_return_nav: if logged_in { Some(Nav::Home) } else { None },
            theme,
            theme_follows_system,
            language,
            language_follows_system,
            settings,
            session: Some(session),
            queue,
            queue_origin: QueueOrigin::None,
            played_history: Vec::new(),
            login_modal_open: false,
            login_epoch: 0,
            login_tick_armed: false,
            login_tick_probe: LoopProbe::new("login_tick"),
            login_refreshed_at: None,
            login_renewals: 0,
            // Linux 启动时还不知道有没有托盘宿主，先按「没有」算；
            // ksni 注册到 watcher 后会回调 watcher_online 打开它。
            tray_available: Arc::new(AtomicBool::new(!cfg!(target_os = "linux"))),
            close_prompt: None,
            queue_menu: None,
            quality_menu: None,
            track_menu: None,
            play_seq: 0,
            playback_error: None,
            engine_error_shown: None,
            consecutive_failures: 0,
            unplayable: UnplayableTracks::default(),
            round_exhausted: None,
            progress_token: None,
            playback_halted: false,
            playing: false,
            recommendation: None,
            loading_recommendation: false,
            discover_tracks: Arc::new(Vec::new()),
            carousel: Carousel::default(),
            discover_source: None,
            loading_discover: false,
            loading_more_discover: false,
            discover_error: None,
            discover_request_seq: 0,
            recommendation_error: None,
            switching_queue: None,
            queue_switch_seq: 0,
            switching_label: language.text("推荐队列").to_string(),
            recommendation_request_seq: 0,
            recommendation_load_seq: 0,
            status_line,
            messages: Vec::new(),
            next_message_id: 0,
            message_timers: HashSet::new(),
            outgoing_lyrics: None,
            lyrics_fade_start: None,
            lyrics_opacity: 0.0,
            can_seek_lyrics: false,
            lyrics: Arc::new(Vec::new()),
            lyrics_kind: LyricsKind::Empty,
            lyrics_track_id: String::new(),
            lyrics_title: String::new(),
            lyrics_artist: String::new(),
            lyrics_cover: String::new(),
            loading_lyrics: false,
            lyrics_error: None,
            lyrics_active: None,
            lyrics_position_seconds: 0.0,
            lyrics_position_anchor: None,
            lyrics_demo_position: None,
            lyrics_resume_pending: false,
            settings_scroll: gpui::ScrollHandle::new(),
            settings_tab: SettingsTab::General,
            settings_select: None,
            settings_eq_expanded: false,
            settings_more_menu: None,
            search_groups_scroll: gpui::ScrollHandle::new(),
            search_tracks_scroll: gpui::UniformListScrollHandle::new(),
            search_artists_scroll: gpui::ScrollHandle::new(),
            search_albums_scroll: gpui::ScrollHandle::new(),
            search_playlists_scroll: gpui::ScrollHandle::new(),
            playlist_grid_scroll: gpui::ScrollHandle::new(),
            middle_drag: ui::middle_drag::MiddleDrag::default(),
            middle_drag_last_frame: None,
            lyrics_scroll: gpui::ScrollHandle::new(),
            lyrics_user_scroll_until: None,
            pending_lyrics_scroll: None,
            lyrics_layout_key: None,
            lyrics_scroll_tween: None,
            lyrics_scroll_tween_index: None,
            lyrics_request_seq: 0,
            search_field: TextField::default(),
            search_drag_by_word: false,
            search_edit_epoch: std::time::Instant::now(),
            search_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            search_focus: cx.focus_handle(),
            search_focus_pending: false,
            workspace_focus: cx.focus_handle(),
            shortcut_focus: cx.focus_handle(),
            modal_focus: cx.focus_handle(),
            modal_focus_pending: false,
            shortcut_capture: None,
            shortcut_note: None,
            shortcuts_dirty: Arc::new(AtomicBool::new(false)),
            results: Arc::new(Vec::new()),
            search_results: SearchResults::default(),
            search_tab: SearchScope::All,
            searching: false,
            search_keyword: String::new(),
            scenes: Arc::new(Vec::new()),
            scene_modes_state: SceneModesState::Idle,
            scene_modes_origin: SceneModesOrigin::Empty,
            scene_modes_refresh_failed: false,
            scene_modes_obtained_at: None,
            scene_modes_preload_pending: false,
            scene_modes_preload_seq: 0,
            scene_modes_seq: 0,
            scene_cards_seq: 0,
            scene_cards: Arc::new(Vec::new()),
            loading_scene_cards: false,
            scene_cards_failed: false,
            scenes_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(theme::space::XL)),
            scene_filter: crate::views::scenes::Filter::All,
            scene_modes_expanded: false,
            liked_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            library_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            discover_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(theme::space::XXL)),
            search_playlist_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            artist_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            album_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            scenes_list_items: 0,
            scenes_width: Arc::new(Mutex::new(0.0)),
            scenes_common_columns: 4,
            scenes_card_columns: 4,
            playlists: Vec::new(),
            liked: Arc::new(Vec::new()),
            liked_ids: Arc::new(HashSet::new()),
            liked_loading: false,
            liked_ids_failed: false,
            loading_library: false,
            loading_liked: false,
            liked_loaded: false,
            liked_scroll: gpui::UniformListScrollHandle::new(),
            list_width: Arc::new(Mutex::new(1200.0)),
            queue_scroll: gpui::UniformListScrollHandle::new(),
            open_playlist: None,
            loading_playlist_detail: false,
            playlist_detail_seq: 0,
            search_playlist: None,
            loading_search_playlist: false,
            open_artist: None,
            loading_artist: false,
            loading_artist_tracks: false,
            open_album: None,
            loading_album: false,
            queue_open: false,
            progress_track_bounds: Arc::new(Mutex::new(None)),
            volume_track_bounds: Arc::new(Mutex::new(None)),
            prefetch_inflight: HashSet::new(),
            prefetch_cooldown_since: HashMap::new(),
            last_prefetch_patrol: std::time::Instant::now(),
            last_cache_check: std::time::Instant::now(),
            auth_epoch: 0,
            logout_in_flight: false,
            scene_cleanup_pending: Arc::new(AtomicUsize::new(0)),
            prefetch_gate: PrefetchGate::default(),
            cache_summary: sodam_core::cache::CacheUsageSummary::default(),
            cache_summary_request_seq: 0,
            // 启动期读一次（和上面的设置载入同一类）：只有一个时间戳和两个计数。
            cache_mark: sodam_core::cache::load_mark(),
            cache_check: sodam_core::cache_check::CacheCheck::default(),
            cache_maintenance_running: false,
            cache_clearing: false,
            batch_upgrade_target: sodam_core::quality::QualityIntent::Tier("lossless".into()),
            batch_upgrade_estimate: None,
            batch_upgrade_estimate_request_seq: 0,
            batch_upgrading: false,
            batch_upgrade_cancel: false,
            batch_upgrade_progress: BatchUpgradeProgress::default(),
            cache_upgrade_attempted: sodam_core::upgrade::UpgradeAttempts::default(),
            cache_upgrade_running: 0,
            log_clearing: false,
            pending_engine_load: None,
            pending_track: None,
            pending_preload: None,
            last_finished_seq: engine_progress.finished_seq,
            last_seek_seq: engine_progress.seek_seq,
            last_error_seq: engine_progress.error_seq,
            progress_preview: None,
            playback_cover: Default::default(),
            theme_snapshot_key: None,
            ambient_transition: theme::AmbientTransition::default(),
            queue_cache: (0, Arc::new(Vec::new())),
            cover_store: CoverStore::default(),
            cover_mailbox,
            heartbeat_wake_tx,
            contributors: ContributorsState::default(),
            settings_signers_open: false,
            signer_bulk_testing: false,
            signer_latency: HashMap::new(),
            signer_form_seq: 0,
            signer_url_field: TextField::default(),
            signer_url_focus: cx.focus_handle(),
            signer_url_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            signer_token_field: TextField::default(),
            signer_token_focus: cx.focus_handle(),
            signer_token_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            login: LoginState::Idle,
            account: None,
            engine,
            play_reporter,
            config_reload,
            config_poll_busy: false,
            env_cookie_opted_out: false,
            volume_drag: sodam_core::drag_session::DragSession::default(),
            eq_curve_cache: crate::ui::eq::EqCurveCache::default(),
            eq_drag: sodam_core::drag_session::DragSession::default(),
            eq_drag_band: None,
            eq_bounds: Arc::new(Mutex::new(None)),
            eq_drag_bounds: None,
            eq_custom_list_expanded: false,
            progress_drag: sodam_core::drag_session::DragSession::default(),
            activation_sub: None,
            settings_writer,
            quit_gate: QuitGate::new(QUIT_PERSIST_TIMEOUT),
        };
        cx.on_app_quit(|root, _cx| {
            sodam_core::flush_global();
            // 正在拖音量 / EQ 就别让这次改动停在内存里：先收尾再刷尾（#259）。
            root.finish_pending_drag_writes();
            // 退出只等这一条队列：启动回存、界面上排队的改动、登出摘 Cookie 都排在里头
            // （#259）。等它在后台线程里刷完，别在 UI 线程等磁盘。
            let flush = root.settings_writer.flush();
            async move {
                flush.await;
                // 上面的日志可能是在第一次 flush 之后写的，退出前再刷一次。
                sodam_core::flush_global();
            }
        })
        .detach();
        // 常用模式的盘上快照先读进内存：进页首帧就是整份列表，不用等读盘、
        // 也不怕签名服务慢（#394）。读盘在后台，读回来再 notify。
        // 排在缓存维护前面：让这几 KB 先读到，别和整棵缓存树的盘点抢 IO。
        root.preload_scene_modes(cx);
        root.check_cache_maintenance(cx);
        // 未登录直接停在设置页，不走 `on_nav_changed`：这里补一次统计，
        // 否则设置页会一直显示 0（启动那一轮维护可能按到期规则跳过）。
        // 维护这轮真跑起来了就不再单独扫：它的盘点结果会直接落进 cache_summary，
        // 再发一次统计只会多扫两棵树、还把这一轮的数字判成过期。
        if root.nav == Nav::Settings && !root.cache_maintenance_running {
            root.refresh_cache_stats(cx);
        }
        if logged_in {
            root.refresh_account(cx);
            root.load_liked_ids(cx);
            root.prefetch_playlists(cx);
            root.start_recommendation(false, cx);
        } else if !had_startup_recovery {
            // 配置恢复提示已在状态行里：不要被登录提示覆盖，用户需要知道坏文件的去向。
            root.set_status_text(root.tr("请先在「设置 → 账户」扫码登录"));
        }
        // 开发/验证便利：`SODAM_QUERY="周杰伦" cargo run -p sodam` 启动即搜索一次
        if let Ok(query) = std::env::var("SODAM_QUERY") {
            if !query.trim().is_empty() {
                root.search_field.set_text(query);
                root.nav = Nav::Search;
                // 直接写 `nav` 要自己补这一步：换页计数记在 `on_nav_changed` 里，
                // 漏了它，启动那轮推荐装载回来就判不出人已经在搜索页。
                root.on_nav_changed(cx);
                root.run_search(cx);
            }
        }
        // 开发/验证便利：`SODAM_NAV=library|l liked|search|scenes|home` 直接落到某个页面
        if let Ok(nav) = std::env::var("SODAM_NAV") {
            root.nav = match nav.trim().to_lowercase().as_str() {
                "home" => Nav::Home,
                "scenes" => Nav::Scenes,
                "search" => Nav::Search,
                "liked" => Nav::Liked,
                "library" => Nav::Library,
                "artist" => Nav::Artist,
                "album" => Nav::Album,
                "settings" => Nav::Settings,
                _ => root.nav,
            };
            root.on_nav_changed(cx);
            cx.notify();
        }
        // 开发/验证便利：`SODAM_LYRICS_DEMO=<秒>` 直接进入歌词页并注入一份逐字样张，
        // 把播放位置固定在该秒数以观察逐字高亮（#80）。不依赖登录与网络。
        //
        // 和 `SODAM_QUERY` / `SODAM_NAV` 同级：只在显式设置时才生效，生产环境不设就等于不存在。
        // 位置来自环境变量，或临时目录里的 `sodam-lyrics-demo` 文件——后者是为了在
        // GUI 会话（无法注入环境变量）里也能触发。
        // 环境变量是**显式**的，任何构建都可用；临时文件只在 debug 构建读取。
        //
        // 文件入口必须限死在 debug：`/tmp` 在 Linux 上所有用户可写，测试残留或
        // 别人创建的同名文件都会把正式版拖进样张模式（换掉队列、真实歌词永不加载、
        // ticker 恒 60fps）。生产二进制不该有这种外部可触发的开关。
        let demo_position = std::env::var("SODAM_LYRICS_DEMO")
            .ok()
            .map(|value| value.trim().to_string())
            .or_else(|| {
                if !cfg!(debug_assertions) {
                    return None;
                }
                std::fs::read_to_string(std::env::temp_dir().join("sodam-lyrics-demo")).ok()
            });
        if let Some(demo_position) = demo_position {
            let position = demo_position.trim().parse::<f64>().unwrap_or(3.0);
            // 折行验证用的一句：内容长、在当前列宽下会折成两行，给足 8 秒以便观察
            // 亮光从第一行推到第二行的全过程（#80）。
            // 行尾空档验证：最后一个词的结束时间早于行结束时间，
            // 用来确认行尾那段空档里亮光仍在推进，而不是一下跳到满格（#80）。
            let wrap_line = "And you think I'm crazy yeah you think I'm crazy";
            let demo = [
                (0.0, "偷偷搭询总没完地坐立难安", 3.0),
                (3.0, "试探说晚安多空泛又心酸", 3.0),
                (7.0, "低头呢喃", 3.0),
                (10.0, "对你的偏爱太过于明目张胆", 3.0),
                (13.0, wrap_line, 8.0),
            ]
            .into_iter()
            .map(|(start, text, duration)| {
                // 前 70% 的字只占 40% 时长，最后 30% 的字占 60% 时长。
                //
                // 真实歌词里每字的演唱时长差异很大（拖长音 vs 快词）。这样构造能
                // 回归两件事：末字不能"唰"一下掠过（按字推进才对），以及末字
                // 恰好走到行结束。
                let words = {
                    let chars: Vec<char> = text.chars().collect();
                    let split = (chars.len() * 7 / 10).max(1);
                    let mut words = Vec::with_capacity(chars.len());
                    let mut at = start;
                    for (index, ch) in chars.iter().enumerate() {
                        let share = if index < split {
                            0.4 / split as f64
                        } else {
                            0.6 / (chars.len() - split).max(1) as f64
                        };
                        let span = duration * share;
                        words.push(sodam_core::models::LyricWord {
                            start_seconds: at,
                            end_seconds: at + span,
                            text: ch.to_string(),
                        });
                        at += span;
                    }
                    words
                };
                LyricLine::new(start, start + duration, text.to_string(), words, true)
            })
            .collect::<Vec<_>>();
            // 歌词页在没有当前曲目时会提前返回占位页，所以样张模式也塞一首假曲目。
            let demo_track = TrackItem {
                id: "sodam-lyrics-demo".to_string(),
                title: "逐字高亮样张".to_string(),
                artist: "SodaM".to_string(),
                duration_seconds: 200,
                ..Default::default()
            };
            root.queue.replace(vec![demo_track], 0);
            root.queue_origin = QueueOrigin::None;
            root.lyrics = Arc::new(demo);
            root.lyrics_kind = LyricsKind::Lines;
            root.lyrics_position_seconds = position;
            root.lyrics_demo_position = Some(position);
            root.lyrics_active = sodam_core::models::active_line_index(&root.lyrics, position);
            root.nav = Nav::Lyrics;
            cx.notify();
        }
        // 封面需求消费循环：邮箱先合并待处理批次，最终去重交给 CoverStore::want。
        // 有活时 60ms 一拍；空下来后睡 500ms，但新需求会立刻把循环叫醒。
        {
            let mailbox = root.cover_mailbox.clone();
            cx.spawn(async move |this, cx| {
                let mut probe = LoopProbe::new("cover");
                loop {
                    probe.tick();
                    let pending = mailbox.take();
                    let mailbox_dropped = mailbox.take_dropped();
                    let had_demand = !pending.is_empty();
                    let stats = if had_demand {
                        probe.app_entry();
                        match this.update(cx, |root, cx| {
                            let queued = root.ensure_covers(&pending, cx);
                            CoverWant {
                                queued,
                                dropped: root.cover_store.take_dropped() + mailbox_dropped,
                            }
                        }) {
                            Ok(stats) => stats,
                            Err(_) => break,
                        }
                    } else {
                        CoverWant::default()
                    };
                    if stats.queued + stats.dropped > 0
                        && log_outlet::enabled(LogLevel::Debug, LogTopic::App)
                    {
                        let queued = stats.queued.to_string();
                        let dropped = stats.dropped.to_string();
                        log_event(
                            LogLevel::Debug,
                            LogTopic::App,
                            "cover_queue",
                            &[("queued", queued.as_str()), ("dropped", dropped.as_str())],
                        );
                    }
                    if had_demand {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(60))
                            .await;
                    } else {
                        // 空队列时把 500ms 定时器和唤醒通道合成一个等待，不额外引入运行时。
                        let idle = cx
                            .background_executor()
                            .timer(std::time::Duration::from_millis(500));
                        let _ = futures_lite::future::or(idle, async {
                            let _ = cover_wake_rx.next().await;
                        })
                        .await;
                    }
                }
            })
            .detach();
        }

        // 开发期滚动压测：`SODAM_SCROLL_TEST=1` 时按行推进滚动，
        // 配合 `SODAM_FRAME_LOG=1`（把 app 话题提到 DEBUG）就能量出「滑动是否掉帧」，不用手工滚。
        if std::env::var("SODAM_SCROLL_TEST").is_ok() {
            let handle = root.liked_scroll.clone();
            cx.spawn(async move |_this, cx| {
                let mut item = 0usize;
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(32))
                        .await;
                    item = if item > 380 { 0 } else { item + 2 };
                    handle.scroll_to_item(item, gpui::ScrollStrategy::Center);
                    cx.refresh();
                }
            })
            .detach();
        }
        Self::start_heartbeat(cx, heartbeat_wake_rx);
        // 歌词逐字高亮需要比主心跳更高的刷新率（#80）。
        Self::start_lyrics_ticker(cx);

        // 开发验证用：`SODAM_AUTOPLAY=1` 进收藏页并自动播放第一首；
        // `SODAM_POPUP=queue|quality` 启动即打开对应弹层（便于截图核对）。
        if std::env::var("SODAM_AUTOLOGIN").is_ok() && !root.settings.cookie.trim().is_empty() {
            root.login_modal_open = true;
            root.restart_login(cx);
        }
        if std::env::var("SODAM_AUTOPLAY").is_ok() {
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(2500))
                    .await;
                this.update(cx, |root, cx| {
                    if !root.liked.is_empty() {
                        root.play_from(root.liked.as_ref().clone(), 0, cx);
                    }
                });
            })
            .detach();
        }
        // 竞态复现：先播 A，300ms 后立刻换 B（验证 A 的加载结果会被丢弃）
        if std::env::var("SODAM_RACE_TEST").is_ok() {
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                for _ in 0..60 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(500))
                        .await;
                    let ready = this.update(cx, |root, _cx| root.liked.len() > 8);
                    if ready {
                        break;
                    }
                }
                // 挑两首「不在缓存里」的歌，才能真正制造「A 还在下载时就切 B」
                let picks = this.update(cx, |root, _cx| {
                    let session = root.session.as_ref()?;
                    let tracks = root.liked.as_ref();
                    let mut picks = Vec::new();
                    for (index, track) in tracks.iter().enumerate() {
                        if !session.is_cached(&track.id) {
                            picks.push(index);
                            if picks.len() == 2 {
                                break;
                            }
                        }
                    }
                    (picks.len() == 2).then_some(picks)
                });
                let Some(picks) = picks else {
                    log_event(
                        LogLevel::Debug,
                        LogTopic::Player,
                        "race_probe_skip",
                        &[("reason", "no_uncached_tracks")],
                    );
                    return;
                };
                let (first, second) = (picks[0].to_string(), picks[1].to_string());
                log_event(
                    LogLevel::Debug,
                    LogTopic::Player,
                    "race_probe_pick",
                    &[("a", first.as_str()), ("b", second.as_str())],
                );
                this.update(cx, |root, cx| {
                    root.play_from(root.liked.as_ref().clone(), picks[0], cx);
                });
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                this.update(cx, |root, cx| {
                    root.play_from(root.liked.as_ref().clone(), picks[1], cx);
                });
            })
            .detach();
        }
        if let Ok(index) = std::env::var("SODAM_JUMP_TEST") {
            let index: usize = index.trim().parse().unwrap_or(0);
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                // 等收藏列表加载完（队列非空）再模拟点击
                for _ in 0..60 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(500))
                        .await;
                    let ready = this.update(cx, |root, _cx| root.queue.len() > index);

                    if ready {
                        break;
                    }
                }
                this.update(cx, |root, cx| {
                    root.jump_in_queue(index, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        if let Ok(value) = std::env::var("SODAM_POPUP") {
            match value.trim() {
                "queue" => root.queue_open = true,
                // 固定锚点：截图核对菜单样式时不必真的点中徽章。
                "quality" => root.quality_menu = Some(gpui::point(px(320.0), px(420.0))),
                // 设置页签名服务面板（#321）：展开即可截图核对列表与表单。
                // `signers-test` 额外触发一次「全部测速」（分波限并发、错峰
                // 发起，开发自查用），仅在显式设置环境变量时生效。
                "signers" => {
                    root.settings_tab = SettingsTab::Advanced;
                    root.settings_signers_open = true;
                }
                "signers-test" => {
                    root.settings_tab = SettingsTab::Advanced;
                    root.settings_signers_open = true;
                    root.measure_all_signers(cx);
                }
                // 「恢复内置」后的自查（#321）：展开面板、重置内置项、再全部测一次延时。
                "signers-restore" => {
                    root.settings_tab = SettingsTab::Advanced;
                    root.settings_signers_open = true;
                    root.restore_builtin_signer(cx);
                    root.measure_all_signers(cx);
                }
                _ => {}
            }
        }
        root
    }
}

/// 搜索框光标的宽度。绘制（`views::search_box`）与滚动判定（`search_fit_caret`、
/// `search_max_scroll`）必须共用这一个值：只按 0 宽度算滚动的话，滚到最右时光标正好
/// 压在 canvas 的裁剪线上，整个被裁掉，看起来就是「末尾没有光标」。
pub(crate) const CARET_WIDTH: gpui::Pixels = gpui::px(2.0);

impl Root {
    /// 按当前 text style 把搜索框内容 shape 成一行。
    ///
    /// 光标位置和点击定位都用**同一条** ShapedLine 量，避免"自己估宽度"和
    /// 实际渲染不一致导致的光标错位（sonora 的 Input 也是这么做的）。
    fn search_shaped_line(&self, window: &Window) -> Option<gpui::ShapedLine> {
        self.search_shaped_line_with(window, theme::text())
    }

    /// 同上，但文字色由调用方给：视图现在要自己 `line.paint` 真实文本（好跟着横向滚动走），
    /// 颜色必须跟 `theme::text()` 一致，不能退回窗口默认色。
    pub(crate) fn search_shaped_line_with(
        &self,
        window: &Window,
        color: gpui::Rgba,
    ) -> Option<gpui::ShapedLine> {
        if self.search_field.is_empty() {
            return None;
        }
        let style = window.text_style();
        let run = gpui::TextRun {
            len: self.search_field.len(),
            font: style.font(),
            color: gpui::Hsla::from(color),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        Some(window.text_system().shape_line(
            self.search_field.text().into(),
            style.font_size.to_pixels(window.rem_size()),
            &[run],
            None,
        ))
    }

    /// 鼠标点击/拖拽位置的窗口内 x → 最近的字符边界（字节下标）。
    ///
    /// 文本是按 `-scroll_x` 绘制的，所以命中测试要先把滚走的那段加回来，否则滚过之后
    /// 点哪儿都会偏。
    pub(crate) fn search_cursor_for_x(&self, x: gpui::Pixels, window: &Window) -> usize {
        let Some(line) = self.search_shaped_line(window) else {
            return 0;
        };
        // canvas 就铺在文本盒上，bounds.left 就是文本起点。
        let origin = self
            .search_bounds
            .get()
            .map(|bounds| bounds.origin.x)
            .unwrap_or_else(|| gpui::px(0.0));
        let local = x - origin + self.search_scroll_x();
        if local <= gpui::px(0.0) {
            return 0;
        }
        line.closest_index_for_x(local).min(self.search_field.len())
    }

    /// 文本坐标系（未计滚动）下某个字节下标的横向位置。
    fn search_text_x(&self, index: usize, window: &Window) -> gpui::Pixels {
        match self.search_shaped_line(window) {
            Some(line) => line.x_for_index(index),
            None => gpui::px(0.0),
        }
    }

    pub(crate) fn search_scroll_x(&self) -> gpui::Pixels {
        gpui::px(self.search_field.scroll_x())
    }

    /// 撤销合并用的时间戳（毫秒，自 `Root` 构造起算）。
    ///
    /// `TextField` 刻意不读时钟：读了就写不出确定性的单测，500ms 合并窗口也没法验证。
    /// 所以时钟留在这里，状态层只接收算好的数。
    pub(crate) fn search_edit_time(&self) -> crate::ui::text_field::Milliseconds {
        self.search_edit_epoch.elapsed().as_millis() as u64
    }

    /// 插入点在输入框内的横向偏移：**已扣掉滚动量**，可以直接当元素的 `left`。
    pub(crate) fn search_caret_x(&self, window: &Window) -> gpui::Pixels {
        let caret = self.search_field.caret();
        self.search_text_x(caret, window) - self.search_scroll_x()
    }

    /// 选区左右两条边（文本坐标系）。无选区时 `None`。
    ///
    /// 单行框的选区必然落在同一行上，所以两端就够，不用像多行编辑器那样逐行切矩形。
    pub(crate) fn search_selection_edges(
        &self,
        window: &Window,
    ) -> Option<(gpui::Pixels, gpui::Pixels)> {
        if !self.search_field.has_selection() {
            return None;
        }
        let range = self.search_field.selection();
        Some((
            self.search_text_x(range.start, window),
            self.search_text_x(range.end, window),
        ))
    }

    /// 文本能横向滚动的最大距离；文本比视口窄时为 0。
    ///
    /// 多留出 `CARET_WIDTH`：插入点在最后一段文字之后时它本身就落在文本宽度上，
    /// 不留这 2px 就永远滚不进视区。
    pub(crate) fn search_max_scroll(&self, window: &Window, width: gpui::Pixels) -> gpui::Pixels {
        let text_width = self
            .search_shaped_line(window)
            .map(|line| line.width())
            .unwrap_or_else(|| gpui::px(0.0));
        (text_width + CARET_WIDTH - width).max(gpui::px(0.0))
    }

    /// 把活动端拉进可视区，只滚到刚好露出（不居中）。返回是否滚了。
    pub(crate) fn search_fit_caret(&mut self, window: &Window, width: gpui::Pixels) -> bool {
        let caret_x = f32::from(self.search_text_x(self.search_field.caret(), window));
        let max = f32::from(self.search_max_scroll(window, width));
        self.search_field
            .ensure_visible(caret_x, f32::from(CARET_WIDTH), f32::from(width), max)
    }

    /// 同上，但宽度取上次绘制记下的文本区宽度（按键路径拿不到布局，只能这样）。
    pub(crate) fn search_fit_caret_in_view(&mut self, window: &Window) {
        let Some(bounds) = self.search_bounds.get() else {
            return;
        };
        self.search_fit_caret(window, bounds.size.width);
    }

    /// 鼠标按下：单击定位、双击选词、三击全选（Chromium 的单行框三击就是 SelectAll）。
    /// 同时记下这次的拖拽粒度，供随后的拖拽沿用。
    pub(crate) fn search_pointer_down(
        &mut self,
        x: gpui::Pixels,
        click_count: usize,
        window: &Window,
    ) -> bool {
        let index = self.search_cursor_for_x(x, window);
        self.search_drag_by_word = click_count >= 2;
        match click_count {
            0 | 1 => self.search_field.set_caret(index),
            2 => self.search_field.select_word_at(index),
            _ => self.search_field.select_all(),
        }
    }

    /// 拖拽扩选：双击起步的拖拽按整词扩（Chromium 会记住 `double_click_word_`，
    /// 否则双击后一拖就退化成字符级），普通拖拽逐字符。
    pub(crate) fn search_pointer_drag(&mut self, x: gpui::Pixels, window: &Window) -> bool {
        let index = self.search_cursor_for_x(x, window);
        if self.search_drag_by_word {
            self.search_field.select_words_through(index)
        } else {
            self.search_field.select_through(index)
        }
    }

    /// 松开鼠标：结束按词拖拽，下一次按下重新判定。
    pub(crate) fn search_pointer_up(&mut self) {
        self.search_drag_by_word = false;
    }

    /// 拖拽选区时按 `delta` 横滚，夹在 `[0, max]` 内。返回是否滚了。
    pub(crate) fn search_scroll_by(
        &mut self,
        delta: gpui::Pixels,
        window: &Window,
        width: gpui::Pixels,
    ) -> bool {
        let max = f32::from(self.search_max_scroll(window, width));
        let desired = self.search_field.scroll_x() + f32::from(delta);
        self.search_field.set_scroll_x(desired, max)
    }
}

/// gpui 的输入协议桥：把平台的 UTF-16 区间换算交给 [`TextField`]，
/// 这里只留「平台说了什么」→「状态怎么变」这一层，外加焦点门禁。
/// 正在接受键盘输入的输入框（#321）：搜索框，或签名服务表单的两个输入之一。
///
/// 三者共用同一套按键动作（`app_text` 的 text_*）与 IME 通道；动作里按焦点
/// 分发到具体字段，新增输入框时在这里登记即可，不必再复制一套按键处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputSlot {
    Search,
    SignerUrl,
    SignerToken,
}

impl Root {
    /// 焦点落在哪个输入框上；都没有时返回 None。
    pub(crate) fn focused_input_slot(&self, window: &Window) -> Option<InputSlot> {
        if self.search_focus.is_focused(window) {
            Some(InputSlot::Search)
        } else if self.signer_url_focus.is_focused(window) {
            Some(InputSlot::SignerUrl)
        } else if self.signer_token_focus.is_focused(window) {
            Some(InputSlot::SignerToken)
        } else {
            None
        }
    }

    /// 当前聚焦输入框的可变借用；按键动作与 IME 都经由这里分发。
    pub(crate) fn focused_input_field(&mut self, window: &Window) -> Option<&mut TextField> {
        match self.focused_input_slot(window) {
            Some(InputSlot::Search) => Some(&mut self.search_field),
            Some(InputSlot::SignerUrl) => Some(&mut self.signer_url_field),
            Some(InputSlot::SignerToken) => Some(&mut self.signer_token_field),
            None => None,
        }
    }

    /// 签名服务表单的两个输入框是否任一持有焦点（#321）。
    pub(crate) fn signer_input_focused(&self, window: &Window) -> bool {
        matches!(
            self.focused_input_slot(window),
            Some(InputSlot::SignerUrl) | Some(InputSlot::SignerToken)
        )
    }
}

impl EntityInputHandler for Root {
    fn text_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        actual_range: &mut Option<std::ops::Range<usize>>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let slot = self.focused_input_slot(window)?;
        let field = self.focused_input_field(window)?;
        let range = field.byte_range_from_utf16(range_utf16);
        let actual = field.utf16_range_from_byte(range.clone());
        actual_range.replace(actual.clone());
        // 掩码输入框不把原文交给平台文本服务（PR #348 四审 L1577）：界面画的是
        // 圆点，输入法 / 系统文本服务却拿到了真 token，掩码就只挡住了眼睛。
        // 返回等长的掩码占位串——长度一致，平台的区间换算与候选窗定位不受影响。
        if slot == InputSlot::SignerToken {
            return Some("•".repeat(actual.len()));
        }
        Some(field.slice(range))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let field = self.focused_input_field(window)?;
        // 组合中上报组合区间，否则上报选区（无选区时是活动端的折叠区间）。
        // `reversed` 要照实给：方向决定 Shift 继续扩选时往哪边长，macOS 的候选窗也读它。
        Some(UTF16Selection {
            range: field.utf16_range_from_byte(field.selection_range()),
            reversed: field.is_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        let slot = self.focused_input_slot(window)?;
        match slot {
            crate::app::InputSlot::Search => self
                .search_field
                .marked()
                .map(|range| self.search_field.utf16_range_from_byte(range)),
            crate::app::InputSlot::SignerUrl => self
                .signer_url_field
                .marked()
                .map(|range| self.signer_url_field.utf16_range_from_byte(range)),
            crate::app::InputSlot::SignerToken => self
                .signer_token_field
                .marked()
                .map(|range| self.signer_token_field.utf16_range_from_byte(range)),
        }
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .focused_input_field(window)
            .map(|field| field.clear_marked())
            == Some(true)
        {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<std::ops::Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_slot = self.focused_input_slot(window) == Some(crate::app::InputSlot::Search);
        let now = self.search_edit_time();
        let Some(field) = self.focused_input_field(window) else {
            return;
        };
        let range = range_utf16.map(|range| field.byte_range_from_utf16(range));
        field.begin_edit();
        field.replace(range, text);
        field.end_edit(now);
        // 表单输入不做横向滚动，光标永远在可见范围内，无需收进视图。
        if search_slot {
            self.search_fit_caret_in_view(window);
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<std::ops::Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_slot = self.focused_input_slot(window) == Some(crate::app::InputSlot::Search);
        let now = self.search_edit_time();
        let Some(field) = self.focused_input_field(window) else {
            return;
        };
        let range = range_utf16.map(|range| field.byte_range_from_utf16(range));
        field.begin_edit();
        field.replace_and_mark(range, new_text);
        field.end_edit(now);
        if search_slot {
            self.search_fit_caret_in_view(window);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        element_bounds: gpui::Bounds<gpui::Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::Bounds<gpui::Pixels>> {
        let slot = self.focused_input_slot(window)?;
        // 候选窗要贴在真正在编辑的那一段下面：整框宽度当锚点会让候选窗一直停在框的左下，
        // 滚过长文本之后更是完全对不上。这里与 `search_cursor_for_x` 共用同一条排版结果。
        // 表单输入（#321）不做横向滚动，候选窗直接锚在整框上。
        if let crate::app::InputSlot::Search = slot {
            let range = self.search_field.byte_range_from_utf16(range_utf16);
            let left = self.search_text_x(range.start, window) - self.search_scroll_x();
            let right = self.search_text_x(range.end, window) - self.search_scroll_x();
            let bounds = self.search_bounds.get().unwrap_or(element_bounds);
            let width = gpui::px(1.0).max(right - left);
            return Some(gpui::Bounds {
                origin: gpui::point(bounds.origin.x + left, bounds.origin.y),
                size: gpui::size(width, bounds.size.height.max(gpui::px(1.0))),
            });
        }
        let bounds = match slot {
            crate::app::InputSlot::SignerUrl => self.signer_url_bounds.get(),
            crate::app::InputSlot::SignerToken => self.signer_token_bounds.get(),
            crate::app::InputSlot::Search => unreachable!("上一分支已返回"),
        }
        .unwrap_or(element_bounds);
        Some(gpui::Bounds {
            origin: gpui::point(bounds.origin.x, bounds.origin.y),
            size: gpui::size(
                bounds.size.width.max(gpui::px(1.0)),
                bounds.size.height.max(gpui::px(1.0)),
            ),
        })
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let slot = self.focused_input_slot(window)?;
        // 语义是 UTF-16 偏移：按点击位置算出字节下标后再换算。
        // 表单输入不支持点击定位（点击只会把光标放到末尾，见面板实现）。
        match slot {
            crate::app::InputSlot::Search => {
                let byte = self.search_cursor_for_x(point.x, window);
                Some(self.search_field.byte_to_utf16(byte))
            }
            crate::app::InputSlot::SignerUrl => Some(
                self.signer_url_field
                    .byte_to_utf16(self.signer_url_field.len()),
            ),
            crate::app::InputSlot::SignerToken => Some(
                self.signer_token_field
                    .byte_to_utf16(self.signer_token_field.len()),
            ),
        }
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_slot = self.focused_input_slot(window) == Some(crate::app::InputSlot::Search);
        let Some(field) = self.focused_input_field(window) else {
            return;
        };
        let range = field.byte_range_from_utf16(range_utf16);
        // 平台交回的是整段区间，此前只取 `start` 会把选区丢掉；这里按真选区收下，
        // 活动端落在区间末尾（方向由两端的大小关系决定）。
        field.set_position(range.end, range.start);
        if search_slot {
            self.search_fit_caret_in_view(window);
        }
        cx.notify();
    }

    fn text_length_utf16(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
        let field = self.focused_input_field(window)?;
        Some(field.utf16_len())
    }

    fn accepts_text_input(&self, window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.focused_input_slot(window).is_some()
    }
}

impl Root {
    pub fn tr(&self, text: &'static str) -> &'static str {
        self.language.text(text)
    }

    /// 听歌模式展示名：中文环境用服务端名，英文环境用固定映射。
    pub fn scene_display_text(&self, sub_queue_type: &str, fallback: &str) -> String {
        scene_mode_text(self.language, sub_queue_type, fallback).to_string()
    }

    pub fn localized(&self, key: &'static str, args: &[String]) -> String {
        self.language.textf(key, args)
    }

    pub fn set_status(&mut self, key: &'static str, args: &[String]) {
        self.set_status_text(self.localized(key, args));
    }

    /// 是否有弹层开着（右键菜单、档位菜单或设置页「更多」菜单）。遮罩与关闭逻辑只看这一处，
    /// 加第四个菜单时不必再改两个地方。
    pub(crate) fn any_menu_open(&self) -> bool {
        self.queue_menu.is_some()
            || self.track_menu.is_some()
            || self.quality_menu.is_some()
            || self.settings_more_menu.is_some()
    }

    /// 普通操作反馈：只进入底部状态行，不触发全局 message。
    ///
    /// 只写状态，不负责重绘——调用方照常 `cx.notify()`（现有写入点都在用户动作或
    /// 后台回调里，本身就会跟着重绘）。
    pub fn set_status_text(&mut self, text: impl Into<String>) {
        self.remember_status(text);
    }

    /// 写入状态行，并把摘掉接口地址之后的文案交回去。
    ///
    /// 提示通道要与状态行同一句，所以两边共用这一处脱敏与写入，不各自再拼一遍。
    fn remember_status(&mut self, text: impl Into<String>) -> String {
        // 内部端点对普通用户既无意义又泄露拓扑；带签名 token 的查询串更早就不该出现。
        // 给维护者看的原文留给日志（`PlaybackFailure::detail`）。
        let text = sodam_core::failure::strip_urls_for_user(&text.into());
        self.status_line.set(text.clone());
        text
    }

    /// 设置改完就排进后台写队列：界面线程只改内存，不碰磁盘。
    ///
    /// 一个例外：扫码登录成功那一次要在界面线程当场写盘，见 `apply_login_cookie`。
    pub(crate) fn save_settings(&mut self) {
        self.settings_writer.schedule(&self.settings);
    }

    /// 托盘现在可用吗：Linux 看桌面有没有 StatusNotifier 宿主，其它平台恒为 true。
    pub(crate) fn tray_available_now(&self) -> bool {
        self.tray_available.load(Ordering::Acquire)
    }

    /// 关窗请求：平台关窗钩子、自绘标题栏的关闭按钮、macOS 的 ⌘W 都走这里。
    ///
    /// 返回值就是「窗口该不该关」：`true` 放行（收进托盘 = 窗口照常关掉、进程按
    /// Explicit 模式留着），`false` 由这里接管（退出走闸门，或者先弹窗问一句）。
    pub(crate) fn handle_close_request(&mut self, cx: &mut Context<Self>) -> bool {
        // 弹窗已经开着：再点一次关闭不叠第二层。
        if self.close_prompt.is_some() {
            return false;
        }
        let tray_available = self.tray_available_now();
        let stored = CloseAction::from_key(&self.settings.close_action);
        let action = CloseAction::decide_from(stored, tray_available);
        // 桌面没有托盘，按退出处理：配置里写的是「收进托盘」或根本没选过。
        // 进程马上就走，界面上说不了话，留一条日志好排查。
        if !tray_available && action == CloseAction::Quit && stored != Some(CloseAction::Quit) {
            log_event(LogLevel::Info, LogTopic::App, "close_without_tray", &[]);
        }
        match action {
            // 收进托盘就是「窗口照常关掉、进程留着」：让平台自己关，不在这里重复销毁。
            // 关窗前先把可能还拖着的滑条会话收掉——窗口移除不会触发激活观察者，
            // Root 又会在托盘里活着，不收就会一直挂着（外部音量重载被吞、心跳常驻热档）。
            CloseAction::Hide => {
                self.abort_slider_drags();
                true
            }
            CloseAction::Quit => {
                self.request_quit(cx);
                false
            }
            CloseAction::Ask => {
                self.close_prompt = Some(ClosePrompt {
                    // 弹窗只在「每次询问」下出现，默认不勾「记住」：想让用户每次都选。
                    // 真嫌烦的人可以在弹窗里勾上，那是他自己改的设置。
                    remember: false,
                });
                self.modal_focus_pending = true;
                cx.notify();
                false
            }
        }
    }

    /// 弹窗里选了「隐藏」或「退出」：勾了「记住我的选择」就先写进设置，然后照做。
    pub(crate) fn resolve_close_prompt(
        &mut self,
        action: CloseAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.close_prompt.take() else {
            return;
        };
        self.reset_modal_focus_state();
        // 记住的是用户点的那个；降级只对这一次关窗生效，别拿瞬时状态改掉偏好。
        if prompt.remember {
            self.settings.close_action = action.key().to_string();
            self.save_settings();
        }
        // 弹窗开着的时候托盘可能已经下线：这时「隐藏」会把用户关在门外，按退出处理。
        let action = match action {
            CloseAction::Hide if !self.tray_available_now() => CloseAction::Quit,
            other => other,
        };
        match action {
            CloseAction::Quit => self.request_quit(cx),
            CloseAction::Hide => {
                // 移除窗口同样不触发激活观察者：先按打断式收尾（进度不 seek）再移除。
                self.abort_slider_drags();
                window.remove_window();
            }
            CloseAction::Ask => {}
        }
    }

    /// 程序主动发起的关窗（自绘标题栏的关闭按钮、macOS 的 ⌘W）：按策略处理，
    /// 放行时自己把窗口收掉——这两个入口没有平台关窗钩子替它们关窗。
    pub(crate) fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.handle_close_request(cx) {
            window.remove_window();
        }
    }

    /// 弹窗关掉后重置与弹窗相关的焦点状态：待收焦点、以及挂住的「待聚焦搜索框」。
    fn reset_modal_focus_state(&mut self) {
        self.modal_focus_pending = false;
        self.search_focus_pending = false;
    }

    /// 关掉弹窗，什么都不做。
    pub(crate) fn cancel_close_prompt(&mut self, cx: &mut Context<Self>) {
        if self.close_prompt.take().is_some() {
            self.reset_modal_focus_state();
            cx.notify();
        }
    }

    /// 用户手动关掉登录弹窗（Esc / 点遮罩 / 关闭按钮）都走这里。
    ///
    /// 顺手换代把在飞的轮询作废：不然关了窗还每 6 秒问一次服务端，最长约 8 分钟，
    /// 等于背着用户打网络（#383）。登录成功、登出那两处对 `login_modal_open` 的赋值
    /// 是另一回事，不走这里。
    pub(crate) fn close_login_modal(&mut self, cx: &mut Context<Self>) {
        if self.login_modal_open {
            self.login_modal_open = false;
            self.reset_modal_focus_state();
            self.login_epoch = self.login_epoch.wrapping_add(1);
            cx.notify();
        }
    }

    /// Esc/Enter 收起当前模态：关窗询问走「取消」，登录二维码关掉。
    ///
    /// 两个弹窗里都没有破坏性默认动作，所以 Enter 和 Esc 一样只是把弹窗收起来。
    pub(crate) fn dismiss_modal(&mut self, cx: &mut Context<Self>) {
        match modal_dismiss_target(self.close_prompt.is_some(), self.login_modal_open) {
            ModalDismissTarget::ClosePrompt => self.cancel_close_prompt(cx),
            ModalDismissTarget::LoginModal => self.close_login_modal(cx),
            ModalDismissTarget::None => {}
        }
    }

    /// 应用内主动退出（托盘「退出」、macOS ⌘Q）：先等设置写队列刷完，再真正退出（#198）。
    ///
    /// GPUI 只给 `on_app_quit` 的等待约 200ms；慢盘 / 杀软扫描 / 写锁被占时写不完。
    /// 这里把等待放到自己的任务里，期间界面保持可交互；再点一次退出，或等满
    /// [`sodam_core::quit_gate::QUIT_PERSIST_TIMEOUT`]，就强制退出。
    pub(crate) fn request_quit(&mut self, cx: &mut Context<Self>) {
        if self.quit_gate.request(std::time::Instant::now()) == QuitRequest::QuitNow {
            // 用户再点一次：不再等写线程，慢盘上也退得掉（#198）。
            self.settings_writer.abandon_on_drop();
            cx.quit();
            return;
        }
        self.set_status_text(self.tr("正在保存…"));
        cx.notify();

        // 正在拖音量 / EQ 就先收尾，否则这次改动还没排进队列，刷尾也刷不到它（#259）。
        self.finish_pending_drag_writes();
        // 只等这一条队列刷完：排队中的改动、启动回存、登出摘 Cookie 都在里头（#259）。
        let flush = self.settings_writer.flush();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        cx.background_spawn(async move {
            flush.await;
            let _ = done_tx.send(());
        })
        .detach();

        // 登出清快照的活也排在这一拍里：数它们还没跑完的个数，一件都不能漏。
        let scene_cleanup_pending = self.scene_cleanup_pending.clone();

        // 用通道 + 轮询：退出这拍只需要「落盘有没有完」一个信号，
        // 20ms 一拍的轮询足够，没必要为它再搭一个 select。
        cx.spawn(async move |this, cx| {
            // 落盘那一下只读一次：读到就记住，别下一拍又读成「还没完」。
            let mut flushed = false;
            loop {
                if !flushed {
                    flushed = matches!(
                        done_rx.try_recv(),
                        Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected)
                    );
                }
                // 落盘写完、旧身份的缓存也删干净才退；任何一件没完都再等一拍。
                if flushed && scene_cleanup_pending.load(Ordering::Acquire) == 0 {
                    break;
                }
                match this.update(cx, |root, _| {
                    let timed_out = root.quit_gate.timed_out(std::time::Instant::now());
                    if timed_out {
                        // 超时强制退出：析构时不再等可能卡在慢 IO 的写线程。
                        root.settings_writer.abandon_on_drop();
                    }
                    timed_out
                }) {
                    Ok(false) => {}
                    // 到点不等了：让用户退得掉，把超时写进日志。
                    Ok(true) => {
                        let timeout_ms = QUIT_PERSIST_TIMEOUT.as_millis().to_string();
                        log_event(
                            LogLevel::Error,
                            LogTopic::App,
                            "quit_persist_timeout",
                            &[("timeout_ms", timeout_ms.as_str())],
                        );
                        break;
                    }
                    // 根实体已经销毁：直接走退出。
                    Err(_) => break,
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(20))
                    .await;
            }
            // 实体不在了说明应用正在销毁，退出已经在路上，不用再补 `cx.quit()`
            // （`AsyncApp::update` 在 app 已释放时会 panic，不能拿来兜底）。
            // 这里用 WeakEntity 更新：实体没了就返回 Err，忽略即可。
            let _ = this.update(cx, |root, cx| {
                root.quit_gate.complete();
                cx.quit();
            });
        })
        .detach();
    }

    /// 技术原文的唯一去处：诊断日志（默认开，写在本机日志目录）。
    /// 界面文案一律不用它——用户只看人话。
    ///
    /// 话题是 `app`：设置保存、登录、搜索、歌单这些非播放链路的失败都归这里。
    /// 播放链路的失败另有 `player` 话题的尝试轨迹，不靠这条。
    /// 进这里的内容不需要自己脱敏：日志出口在写盘前统一切断查询串与凭据。
    pub(crate) fn log_failure(&self, context: &str, error: impl std::fmt::Display) {
        let detail = error.to_string();
        log_event(
            LogLevel::Error,
            LogTopic::App,
            "failure",
            &[("context", context), ("detail", detail.as_str())],
        );
    }

    /// 记录技术原文，并返回给用户看的那一句。
    ///
    /// 界面文案一律走这里，不再复述 `{err}`：普通用户看 `tls connection init failed`
    /// 得不到任何行动信息，而它也不该被藏进折叠区——原文的去处是日志。
    pub(crate) fn failure_text(
        &self,
        context: &str,
        error: impl std::fmt::Display,
        text: &'static str,
    ) -> String {
        self.log_failure(context, error);
        self.tr(text).to_string()
    }

    /// 重要成功结果：状态 + 全局轻提示。
    #[allow(dead_code)] // 公共 API 给不重复的 user-triggered success
    pub fn notify_success(&mut self, text: impl Into<String>) -> u64 {
        self.notify_message(ui::message::MessageKind::Success, text.into(), None)
    }

    /// 同一来源的成功提示只保留一条。
    pub fn notify_success_once(&mut self, key: &str, text: impl Into<String>) -> u64 {
        self.notify_message(ui::message::MessageKind::Success, text.into(), Some(key))
    }

    /// 重要警告：状态 + 全局轻提示。
    #[allow(dead_code)] // 公共 API 给不重复的 user-triggered warning
    pub fn notify_warning(&mut self, text: impl Into<String>) -> u64 {
        self.notify_message(ui::message::MessageKind::Warning, text.into(), None)
    }

    /// 同一来源的警告只保留一条。
    pub fn notify_warning_once(&mut self, key: &str, text: impl Into<String>) -> u64 {
        self.notify_message(ui::message::MessageKind::Warning, text.into(), Some(key))
    }

    /// 需要用户注意的可恢复错误：状态 + 全局轻提示。
    #[allow(dead_code)] // 留给不重复的 user-triggered errors
    pub fn notify_error(&mut self, text: impl Into<String>) -> u64 {
        self.notify_message(ui::message::MessageKind::Error, text.into(), None)
    }

    /// 同一来源的重复错误替换旧提示，避免轮询/重试堆成消息墙。
    pub fn notify_error_once(&mut self, key: &str, text: impl Into<String>) -> u64 {
        self.notify_message(ui::message::MessageKind::Error, text.into(), Some(key))
    }

    pub(crate) fn notify_message(
        &mut self,
        kind: ui::message::MessageKind,
        text: String,
        key: Option<&str>,
    ) -> u64 {
        // 两条通道拿同一句文案（脱敏与写入都由 `remember_status` 负责），
        // 轻提示 3 秒就走，状态行留到 5 秒。
        let message = self.remember_status(text);
        self.push_message_with_key(kind, message, Some(ui::message::DEFAULT_DURATION), key)
    }

    /// 只应用语言、不保存：设置页与热重载共用这一套应用逻辑（#185）。
    ///
    /// 空/未识别的值回退到跟随系统；调用方自己决定要不要回写 `settings.language`。
    pub(crate) fn apply_language_state(&mut self, key: &str, cx: &mut Context<Self>) {
        // 只有 macOS 要刷菜单栏；其它平台该参数用不上。
        #[cfg(not(target_os = "macos"))]
        let _ = cx;
        match Language::from_key(key) {
            Some(Language::System) | None => {
                self.language = Language::system_locale();
                self.language_follows_system = true;
            }
            Some(language) => {
                self.language = language;
                self.language_follows_system = false;
            }
        }
        // macOS 菜单栏的标题也要跟着换语言。
        #[cfg(target_os = "macos")]
        crate::menus::refresh(cx, self.language);
    }

    /// 清掉设置页当前行的行内提示（按键、按钮、换页都走这里）。
    pub(crate) fn clear_shortcut_note(&mut self) {
        self.shortcut_note = None;
    }

    pub fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        self.apply_language_state(language.key(), cx);
        self.settings.language = language.key().to_string();
        // 落盘排进后台队列；写失败了下一拍由心跳写进状态行，不在这里等磁盘。
        self.save_settings();
        let status = if language.is_zh() {
            language.text("语言已切换为中文").to_string()
        } else {
            language.text("语言已切换为英文").to_string()
        };
        self.set_status_text(status);
        cx.notify();
    }
}

impl Root {
    /// 登录二维码弹层现在看得见吗：开关打开，而且还没登录。
    ///
    /// 渲染、倒计时重绘、轮询任务都用这一处判断，省得三处各写一遍条件再走散（#353）。
    pub(crate) fn login_modal_visible(&self) -> bool {
        self.login_modal_open && self.settings.cookie.trim().is_empty()
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 切页或窗口失焦后，不等鼠标事件也立刻停手。
        let current_nav = self.nav;
        let window_active = window.is_window_active();
        self.middle_drag.sync_context(current_nav, window_active);
        // 滑条拖动的失焦收尾挂在窗口激活事件的观察者上（见 watch_window_activation），
        // 不靠 render：窗口最小化 / 藏进托盘后可能再也不刷帧，靠 render 判转变会漏掉。
        // Windows 自绘标题栏（系统标题栏被 WM_NCCALCSIZE 去掉）；macOS 用系统红绿灯。
        // Linux 交给设置项：默认 auto 跟随桌面协商结果 —— GNOME 这类要求客户端装饰的
        // 桌面需要自绘，Hyprland/sway 这类平铺桌面协商成服务端装饰但不画标题栏，
        // 用户也可以在设置里强制显示或隐藏。
        let own_titlebar = if cfg!(target_os = "windows") {
            true
        } else if cfg!(target_os = "macos") {
            false
        } else {
            sodam_core::config::TitlebarMode::from_key(&self.settings.titlebar).draws_titlebar(
                matches!(window.window_decorations(), Decorations::Client { .. }),
            )
        };
        let content_top = if own_titlebar {
            ui::titlebar::STRIP_HEIGHT
        } else if cfg!(target_os = "macos") {
            theme::sidebar::MAC_TITLEBAR_H
        } else {
            0.0
        };
        let sidebar_width = theme::sidebar::WIDTH;
        let titlebar_anchor = self.titlebar_anchor.clone();
        // 弹窗是模态：开着就把焦点收进弹窗，让 Esc/Enter 先落到它身上，全局快捷键也被
        // `modal` 上下文挡掉。只在打开时收一次（`modal_focus_pending`），收过就不再抢，
        // 弹窗内部怎么切焦点都不受影响；但「当前窗口没有任何焦点元素」时也要收一次——
        // 比如从托盘恢复出来的新窗口，焦点是空的，不收的话可见弹窗的 Esc/Enter 就收不到。
        // 关掉后把焦点还回根元素，别停在已经不在树里的句柄上，否则带谓词的快捷键会整片失效。
        let modal_open = self.close_prompt.is_some() || self.login_modal_visible();
        if modal_open {
            // 打开时收一次焦点；窗口若没有任何焦点元素（比如从托盘恢复的新窗口）也补收一次。
            // 合成一个条件是因为 clippy 不允许两个相同的 if 分支；`focus` 落上后 `focused` 就不再是
            // None，无焦点兜底自然只触发一次，不会变成每帧抢。
            if std::mem::take(&mut self.modal_focus_pending) || window.focused(cx).is_none() {
                window.focus(&self.modal_focus, cx);
            }
        } else if window.focused(cx).is_none()
            || self.modal_focus.is_focused(window)
            || (self.nav != Nav::Settings
                && (self.shortcut_focus.is_focused(window) || self.signer_input_focused(window)))
        {
            // 没有元素聚焦时把焦点收回根元素；刚关掉弹窗时也一样收回来。
            window.focus(&self.workspace_focus, cx);
        }
        // Ctrl+F 的焦点不在动作里落：从别的页过来时搜索框要到这一帧的渲染才进 dispatch
        // tree，早一帧 focus 拿不到 `input` 上下文。这里与上面收回根焦点是同一处时机。
        // 弹窗开着时先不抢搜索框焦点：Ctrl+F 设了「待聚焦搜索框」，但关窗询问/登录弹窗可能
        // 刚弹出来，这里再抢会把焦点从弹窗夺走，Esc/Enter 就收不到。等弹窗关掉、下一帧再落。
        if self.search_focus_pending && !modal_open {
            self.search_focus_pending = false;
            window.focus(&self.search_focus, cx);
        }
        // 开发期帧耗时探针（`SODAM_FRAME_LOG=1` 把 app 话题提到 DEBUG）：渲染超过 16ms 就打一行。
        // 排查「UI 卡死」先看这里，而不是靠感觉。
        let frame_started = std::time::Instant::now();
        if self.theme_follows_system {
            self.theme = theme::theme_from_appearance(window.appearance());
        }
        theme::set_theme(self.theme);
        if self.nav == Nav::Scenes {
            self.sync_scenes_list();
        }
        let ambient_url = self.queue.current().map(|track| track.cover.clone());
        let ambient_color = ambient_url
            .as_deref()
            .and_then(|url| self.cover_store.color(url));
        if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
            let current = self
                .queue
                .current()
                .map(|track| track.title.clone())
                .unwrap_or_default();
            let url = ambient_url.clone().unwrap_or_default();
            let color = ambient_color
                .map(|rgb| format!("{rgb:?}"))
                .unwrap_or_else(|| "none".to_string());
            // 这条在渲染路径上：只在值变化时记一行。否则详细日志一开就每帧一行，
            // 真正要看的记录会被自己挤掉。
            let snapshot_key = format!("{current}\t{url}\t{color}");
            if self.theme_snapshot_key.as_deref() != Some(snapshot_key.as_str()) {
                self.theme_snapshot_key = Some(snapshot_key);
                log_event(
                    LogLevel::Debug,
                    LogTopic::App,
                    "theme_snapshot",
                    &[
                        ("current", current.as_str()),
                        ("url", url.as_str()),
                        ("color", color.as_str()),
                    ],
                );
            }
        }
        let tint = ambient_color.filter(|_| self.settings.cover_tint);
        if self.ambient_transition.update(tint, frame_started) {
            window.request_animation_frame();
        }
        // 滚动位置依赖排版。尺寸变化时必须等这一帧完成布局，不能用旧的行高启动补间。
        let layout = (self.nav == Nav::Lyrics).then(|| {
            let size = window.viewport_size();
            (
                self.queue_open,
                f32::from(size.width).to_bits(),
                f32::from(size.height).to_bits(),
            )
        });
        let layout_changed = self.lyrics_layout_key != layout;
        self.lyrics_layout_key = layout;
        if layout_changed {
            self.cancel_lyrics_scroll_tween();
            self.pending_lyrics_scroll = None;
        } else {
            self.flush_pending_lyrics_scroll();
        }
        if layout.is_none() {
            self.playback_cover = Default::default();
            self.outgoing_lyrics = None;
            self.lyrics_opacity = 0.0;
            self.lyrics_fade_start = None;
        }
        // 中键距离驱动自动滚动（#182）：指针只决定速度，位置由这里的帧循环
        // 每帧按 `速度 × dt` 积分。指针停住不动时没有鼠标事件，滚动全靠帧回调；
        // 松手、切页、失焦后 `middle_drag` 被清掉，`is_scrolling` 变 false，
        // 循环自然停住，不白烧 CPU。
        if self.middle_drag.is_scrolling() {
            self.advance_middle_drag_scroll(window);
            window.request_animation_frame();
        }
        // 歌词滚动过渡进行中：用**帧回调**驱动下一帧，而不是等背景 timer。
        //
        // `background_executor().timer(16ms)` 不是帧同步的：Windows 默认计时器精度
        // 约 15.6ms，再叠上调度延迟，实际可能只有 30fps 且间隔不匀 —— 观感就是
        // "滑得一顿一顿"。`request_animation_frame` 对齐平台的刷新节奏，
        // 才是真正的逐帧动画。
        if self.lyrics_scroll_animating() {
            // 每帧推进一次插值，再请求下一帧（帧回调天然与 VSync 对齐）。
            if self.advance_lyrics_scroll_tween() {
                window.request_animation_frame();
            }
        }
        if self.nav == Nav::Lyrics {
            // 续帧只看「在播」；外推位置还要求时长已知（`duration > 0`）。
            // 两个判定分开：接口没给时长的曲目也要让逐字亮光按帧推进，只是位置不外推。
            let mut playing = false;
            self.can_seek_lyrics = false;
            let position = if let Some(demo) = self.lyrics_demo_position {
                demo
            } else {
                // 音频线程每 100ms 才更新一次快照，而这里以 60fps 重绘。直接读快照会让
                // 逐字亮光每 100ms 才跳一格——肉眼看就是“一顿一顿”。
                // 这里按本地时钟在两次快照之间做线性外推，让高亮连续推进。
                //
                // 只在**播放中**外推：暂停时位置本就不该变。
                // “不回退”由 `extrapolate_position` 保证：`Instant` 单调，
                // 且快照值变化时会重新锚定，不会把旧外推叠加上去。
                let snapshot = self.engine.snapshot();
                // 下载和歌词请求并行。新歌词先到时，不能拿旧曲的播放位置去滚动它。
                let now = frame_started;
                let raw = snapshot.position_seconds;
                let matches = self.lyrics_match_snapshot(&snapshot);
                self.can_seek_lyrics =
                    matches && self.pending_track.is_none() && snapshot.duration_seconds > 0.0;
                if !matches {
                    self.lyrics_position_anchor = None;
                    0.0
                } else if snapshot.playing && snapshot.duration_seconds > 0.0 {
                    playing = true;
                    let anchor = self.lyrics_position_anchor.unwrap_or((now, raw));
                    let (position, anchor) = sodam_core::models::extrapolate_position(
                        anchor,
                        raw,
                        now,
                        snapshot.duration_seconds,
                        LYRIC_LOOKAHEAD_SECONDS,
                    );
                    self.lyrics_position_anchor = Some(anchor);
                    position
                } else {
                    playing = snapshot.playing;
                    self.lyrics_position_anchor = Some((now, raw));
                    raw
                }
            };
            // 逐字高亮需要每帧的播放位置：存下来给 `lyrics_view` 用，
            // 不能在渲染函数里再取一次快照（那要多一次锁）。
            self.lyrics_position_seconds = position;
            // 高亮的"当前句"严格按**本句的时间区间**判定，不带任何提前量。
            //
            // 提前量会让上一句在还差几百毫秒时就被标成"已唱过"，于是它最后几个字
            // 还没走完就被整行点亮（#80 实测："最后一个字一下亮了，然后立刻换下一句"）。
            let active = sodam_core::models::active_line_index(&self.lyrics, position);
            let changed_line = self.lyrics_active != active;
            self.lyrics_active = active;
            // 用户刚手动滚过就让位，别把视图拽回去（官方同样是滚轮后 5 秒内不跟随）。
            let user_scrolling = self
                .lyrics_user_scroll_until
                .is_some_and(|until| std::time::Instant::now() < until);
            // 滚动跟随**与高亮同一个判定**，不再提前。
            //
            // 早先这里用 `position + 0.25` 让下一句提前进入视野，结果是滚动动画
            // 先跑、上一句还亮着，看起来像"还没唱完就开始跳"。现在两者同步：
            // 上一句交出高亮的同时，才开始把它滑上去。
            if let Some(index) = active {
                if !user_scrolling {
                    if changed_line || layout_changed {
                        // 新句放大、旧句缩小都可能改变折行数。此时 ScrollHandle 仍是
                        // 上帧的行高，等本帧排完再按新几何启动滚动，避免二次修正。
                        self.cancel_lyrics_scroll_tween();
                        self.pending_lyrics_scroll = Some(index);
                        window.request_animation_frame();
                    } else {
                        self.scroll_lyrics_to(index);
                    }
                    // 刚刚创建的补间必须当场请求下一帧。
                    //
                    // 上面那段 `if self.lyrics_scroll_animating()` 在本函数**更早**的位置，
                    // 那时补间还不存在；而 ticker 又因"动画进行中"退回空闲档不 notify，
                    // 所以下一次渲染最多要等一个主心跳周期 —— 单行滚动只有 180ms，
                    // 第一次推进就直接到 1.0，自动换句的"滑上去"会变成瞬移。
                    if self.lyrics_scroll_animating() {
                        window.request_animation_frame();
                    }
                }
            }
            // 逐字亮光同样要靠帧回调推进：驱动它的后台 timer 在 Windows 上实测只有
            // 24–44Hz（16ms 睡眠叠加计时器精度），重绘被拖成 30fps 量级且间隔不匀。
            // 走字期间每帧补一次请求，高亮才和平台刷新节奏对齐；timer 那边只要在
            // 下一句开始前叫醒一次就够。
            if playing
                && self
                    .lyrics_active
                    .and_then(|index| self.lyrics.get(index))
                    .is_some_and(|line| actions::line_undergoing_reveal(line, position))
            {
                window.request_animation_frame();
            }
        }
        // 倒计时文案是渲染时按钟表现算的，没人重绘它就停住；等待扫码时补一秒一拍（#353）。
        if self.login_modal_visible() && matches!(&self.login, LoginState::Waiting { .. }) {
            self.schedule_login_tick(cx);
        }
        let element = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            // 根元素持焦点 + 挂基础上下文：带谓词的快捷键绑定要有非空上下文栈才生效。
            .track_focus(&self.workspace_focus)
            .key_context(crate::shortcuts::BASE_CONTEXT)
            // 中键按下由各个滚动区自己上报；移动、松开、窗口外松开统一在根上收，
            // 这样鼠标拖出原来的区域也还滚同一个目标。
            //
            // 音量条 / 进度条的左键拖动也走这里：只有从滑条上按下（滑条自己的
            // on_mouse_down 已置位会话）才续跟，松手 / 拖出 / 在别处松开都由根收尾（#379）。
            .on_mouse_move(
                cx.listener(|root, event: &gpui::MouseMoveEvent, window, cx| {
                    root.on_root_mouse_move(event, window, cx);
                }),
            )
            .on_mouse_up(
                gpui::MouseButton::Middle,
                cx.listener(|root, _event: &gpui::MouseUpEvent, _window, _cx| {
                    root.finish_middle_drag();
                }),
            )
            .on_mouse_up_out(
                gpui::MouseButton::Middle,
                cx.listener(|root, _event: &gpui::MouseUpEvent, _window, _cx| {
                    root.finish_middle_drag();
                }),
            )
            // 左键在滑条以外按下：若还挂着上一轮丢过松手的会话，先收掉，免得新拖动带旧预览。
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|root, event: &gpui::MouseDownEvent, _window, cx| {
                    root.on_root_left_press(event.position, cx);
                }),
            )
            // 左键松手（窗口内任何地方）和拖出窗口松开：都按最后位置收尾两个滑条会话。
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|root, _event: &gpui::MouseUpEvent, _window, cx| {
                    root.on_root_left_release(cx);
                }),
            )
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|root, _event: &gpui::MouseUpEvent, _window, cx| {
                    root.on_root_left_release(cx);
                }),
            )
            // 焦点在窗口内的任何地方都能命中：根元素是全部聚焦节点的共同祖先。
            .on_action(cx.listener(Root::focus_search))
            .bg(theme::stage_base())
            .child(theme::ambient_glows())
            .text_color(ui::theme::text())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(ui::sidebar::render(
                        self,
                        cx,
                        content_top,
                        sidebar_width,
                        f32::from(window.viewport_size().height) - theme::PLAYER_H,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            // 窗口控件只下移内容，背景仍铺到窗口顶部。
                            .pt(px(content_top))
                            .child(views::render(self, window, content_top, sidebar_width, cx)),
                    )
                    .when(self.queue_open, |this| {
                        this.child(ui::player_bar::queue_drawer(self, cx, own_titlebar))
                    }),
            )
            .child(ui::player_bar::render(self, cx))
            // 普通操作反馈的固定出口：播放栏上方的一行状态。绝对定位，出现与消失
            // 都不推挤页面；层级在弹层之下，所以菜单、遮罩、message 都压得住它。
            .when_some(
                ui::status_line::render(self, sidebar_width, cx),
                |this, status| this.child(status),
            )
            // 标题栏覆盖在各面板背景之上；不再单独占一行而截断侧栏底色。
            // 放在普通内容之后、弹层之前，控制按钮可点击，弹层仍能覆盖标题栏。
            .when(own_titlebar, |this| {
                this.child(ui::titlebar::render(window, &titlebar_anchor))
            })
            .when(self.track_menu.is_some(), |this| {
                this.child(crate::views::track_menu(self, cx))
            })
            .when_some(self.quality_menu, |this, position| {
                this.child(ui::player_bar::quality_menu(self, cx, position))
            })
            .when(self.login_modal_visible(), |this| {
                this.child(crate::views::login_modal(self, cx))
            })
            .when(self.close_prompt.is_some(), |this| {
                this.child(crate::views::close_prompt(self, cx))
            })
            .when_some(ui::message::render(self, cx), |this, message| {
                this.child(message)
            })
            .when(self.any_menu_open(), |this| {
                // 透明遮罩：点任何地方都关掉右键菜单；
                // 菜单本身层级更高（priority 2 > 1），点菜单不会走到这里。
                this.child(
                    gpui::deferred(
                        div()
                            .id("menu-scrim")
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .size_full()
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|root, _event, _window, cx| {
                                    if root.any_menu_open() {
                                        root.queue_menu = None;
                                        root.track_menu = None;
                                        root.quality_menu = None;
                                        root.settings_more_menu = None;
                                        cx.notify();
                                    }
                                }),
                            )
                            // 挡住鼠标，别让「点外面关菜单」这一下又穿透到下面的按钮上。
                            .occlude(),
                    )
                    .with_priority(1),
                )
            });
        if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
            let elapsed = frame_started.elapsed().as_millis();
            if elapsed > 16 {
                let rows = match self.nav {
                    Nav::Search => self.results.len(),
                    Nav::Liked => self.liked.len(),
                    Nav::Library => self.playlists.len(),
                    _ => 0,
                };
                let elapsed_ms = elapsed.to_string();
                let nav = format!("{:?}", self.nav);
                let rows = rows.to_string();
                log_event(
                    LogLevel::Debug,
                    LogTopic::App,
                    "frame_slow",
                    &[
                        ("elapsed_ms", elapsed_ms.as_str()),
                        ("nav", nav.as_str()),
                        ("rows", rows.as_str()),
                    ],
                );
            }
        }
        element
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_verify_window_result, modal_dismiss_target, verify_window_step, CoverMailbox,
        ModalDismissTarget, VerifyWindowState, VerifyWindowStep, COVER_MAILBOX_CAPACITY,
    };

    /// 两个弹窗都开着时，Esc/Enter 先收关窗询问；只剩登录弹窗才收登录。
    #[test]
    fn dismiss_prefers_close_prompt_when_both_open() {
        assert_eq!(
            modal_dismiss_target(true, true),
            ModalDismissTarget::ClosePrompt
        );
        assert_eq!(
            modal_dismiss_target(true, false),
            ModalDismissTarget::ClosePrompt
        );
        assert_eq!(
            modal_dismiss_target(false, true),
            ModalDismissTarget::LoginModal
        );
        assert_eq!(modal_dismiss_target(false, false), ModalDismissTarget::None);
    }

    /// 渲染推一条需求，消费循环要被叫醒，`take` 一次拿干净。
    #[test]
    fn cover_mailbox_requests_wake_and_drain() {
        let (wake, mut rx) = futures_channel::mpsc::channel::<()>(1);
        let mailbox = CoverMailbox::new(wake);

        mailbox.request("cover-a");
        assert!(rx.try_recv().is_ok(), "有需求要叫醒消费循环");
        assert_eq!(mailbox.take(), vec!["cover-a".to_string()]);
        assert!(mailbox.take().is_empty());
    }

    #[test]
    fn cover_mailbox_coalesces_duplicates_and_resets_after_take() {
        let (wake, _rx) = futures_channel::mpsc::channel::<()>(1);
        let mailbox = CoverMailbox::new(wake);

        mailbox.request(" cover-a ");
        mailbox.request("cover-a");
        mailbox.request("   ");
        assert_eq!(mailbox.take(), vec!["cover-a".to_string()]);

        mailbox.request("cover-a");
        assert_eq!(mailbox.take(), vec!["cover-a".to_string()]);
    }

    #[test]
    fn cover_mailbox_cap_evicts_oldest_and_keeps_newest() {
        let (wake, mut rx) = futures_channel::mpsc::channel::<()>(0);
        let mailbox = CoverMailbox::new(wake);

        for index in 0..COVER_MAILBOX_CAPACITY {
            mailbox.request(&format!("cover-{index}"));
        }
        mailbox.request("cover-0");
        mailbox.request("cover-extra");

        let pending = mailbox.take();
        assert_eq!(pending.len(), COVER_MAILBOX_CAPACITY);
        assert_eq!(pending.first(), Some(&"cover-1".to_string()));
        assert_eq!(pending.last(), Some(&"cover-extra".to_string()));
        assert!(!pending.iter().any(|url| url == "cover-0"));
        assert!(rx.try_recv().is_ok(), "有新需求要叫醒消费循环");
        assert!(rx.try_recv().is_err(), "唤醒信号只保留一个");
        assert_eq!(mailbox.take_dropped(), 1, "邮箱挤掉也要记账");
        assert_eq!(mailbox.take_dropped(), 0, "日志计数取走一次就清零");

        mailbox.request("cover-0");
        assert_eq!(mailbox.take(), vec!["cover-0".to_string()]);
    }

    const FAILED_TEXT: &str = "打开验证窗口失败，请改用官方客户端导出 Cookie。";
    const OPENED_TEXT: &str = "验证窗口已打开；完成后这里会自动更新";

    /// 验证窗口只开一次；打开失败后文案不被轮询状态盖掉（#186）。
    #[test]
    fn verify_window_step_opens_once_and_keeps_failure_text() {
        assert_eq!(
            verify_window_step(VerifyWindowState::NotRequested, true),
            VerifyWindowStep::Open,
            "需要验证且还没试过，这一轮去打开"
        );
        assert_eq!(
            verify_window_step(VerifyWindowState::Opened, true),
            VerifyWindowStep::ShowOpened,
            "已经打开过，不重复开窗"
        );
        assert_eq!(
            verify_window_step(VerifyWindowState::Failed, true),
            VerifyWindowStep::KeepFailed,
            "打开失败过，保留错误文案"
        );
        for window in [
            VerifyWindowState::NotRequested,
            VerifyWindowState::Opened,
            VerifyWindowState::Failed,
        ] {
            assert_eq!(
                verify_window_step(window, false),
                VerifyWindowStep::PollStatus,
                "服务端不再要求验证时按轮询状态推进"
            );
        }
    }

    /// 失败文案真的留在状态里：模拟失败后再来一轮要求验证的轮询（#186）。
    #[test]
    fn failed_window_keeps_error_text_across_polls() {
        let mut need = true;
        let mut status = FAILED_TEXT.to_string();

        apply_verify_window_result(
            VerifyWindowState::Failed,
            &mut need,
            &mut status,
            "等待扫码…".to_string(),
            true,
            OPENED_TEXT,
        );
        assert_eq!(status, FAILED_TEXT, "失败文案不能被轮询状态盖掉");
        assert!(need, "仍然需要二次验证");

        // 服务端这一轮没再要求验证，也不该把失败原因抹掉
        apply_verify_window_result(
            VerifyWindowState::Failed,
            &mut need,
            &mut status,
            "等待扫码…".to_string(),
            false,
            OPENED_TEXT,
        );
        assert_eq!(status, FAILED_TEXT, "失败文案留到流程结束或重新登录");
        assert!(!need);

        // 打开成功：显示「已打开」
        apply_verify_window_result(
            VerifyWindowState::Opened,
            &mut need,
            &mut status,
            "等待扫码…".to_string(),
            true,
            OPENED_TEXT,
        );
        assert_eq!(status, OPENED_TEXT);

        // 服务端不再要求验证：照常显示轮询文案
        apply_verify_window_result(
            VerifyWindowState::Opened,
            &mut need,
            &mut status,
            "已登录".to_string(),
            false,
            OPENED_TEXT,
        );
        assert_eq!(status, "已登录");
        assert!(!need);
    }
}
