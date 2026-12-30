//! 用户动作层：搜索、推荐、媒体库、播放和封面加载。
//!
//! [`Root`] 的字段定义在 [`super`]，这里按领域拆分实现，避免单文件继续膨胀。

#[path = "app_discover.rs"]
pub(crate) mod discover;

use crate::loop_probe::LoopProbe;
use crate::ui::i18n::Language;
use crate::ui::middle_drag::DragTarget;
use crate::ui::player_bar::VOLUME_THUMB;
use crate::ui::theme::{self, ThemeKind};
use futures_lite::StreamExt;
use gpui::prelude::*;
use gpui::Context;
use sodam_core::audio::PlaybackSnapshot;
use sodam_core::cache_check::{Blockers, MaintenanceAsk, MaintenanceDecision, MaintenanceTrigger};
use sodam_core::config::EnvCookieFill;
use sodam_core::contributors::ContributorsLoad;
use sodam_core::cover::CoverOutcome;
use sodam_core::failure::{
    PlayBudget, PlaybackFailure, RecoveryAction, Stage, UnplayableReason, UnplayableTracks,
};
use sodam_core::library::RecommendationSource;
use sodam_core::log_outlet::{self, log_event, LogLevel, LogTopic};
use sodam_core::login::LoginStatus;
use sodam_core::models::{
    has_server_modes, LyricLine, LyricsKind, PlaylistItem, SceneItem, TrackItem,
};
use sodam_core::play_failure::{
    counts_consecutive_failure, decide_play_failure, Advance, FailureRecord, Halt, NoticeChannel,
    NoticeSlot, PlayFailureDecision, PlayFailureInput, PlayIntent,
};
use sodam_core::playback_trace::{drive_play_attempt, PlaybackTrace};
use sodam_core::prefetch::{is_global_failure, SuspensionClass};
use sodam_core::session::Session;
use sodam_core::settings_writer::{FailureKind, SignOut, WriteFailure};
use sodam_core::upgrade::{
    identity_change, stop_reason, IdentityChange, NotImprovedReason, Outcome, StopConditions,
    StopReason, Tally,
};
use sodam_core::Settings;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use super::{
    apply_verify_window_result, status_label, verify_window_step, BatchUpgradeProgress, LoginState,
    Nav, QueueOrigin, Root, SceneModesOrigin, SceneModesState, VerifyWindowState, VerifyWindowStep,
    QUEUE_STOPPED_TEXT, REMOTE_TEXT, RETRY_TEXT, SAVE_TEXT, STARTUP_SAVE_TEXT,
};

use sodam_core::queue::{PlayMode, Queue};

/// 登出这一路还没走完的件数挂在 `Root::scene_cleanup_pending` 上：退出闸门等它归零。
///
/// 用 Drop 而不是在任务末尾减：任务被取消时也得减，否则退出会白等到超时。
struct SceneCleanupGuard(Arc<AtomicUsize>);

impl SceneCleanupGuard {
    fn begin(pending: &Arc<AtomicUsize>) -> Self {
        pending.fetch_add(1, Ordering::AcqRel);
        Self(pending.clone())
    }
}

impl Drop for SceneCleanupGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 单首 / 批量两条路各自的日志级别。
///
/// 用带名字的字段而不是两个挨着的 `LogLevel`：同一个类型相邻，调用点写反了照样编译过，
/// 只会变成「成功记 WARN、失败记 INFO」这种测不出来的错。
#[derive(Clone, Copy)]
struct UpgradeLogLevels {
    success: LogLevel,
    failure: LogLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchUpgradeNotice {
    Status(String),
    Success(String),
    Warning(String),
}

// 失败优先于成功：有失败就让用户看见；全零只走普通状态兜底。
fn batch_upgrade_notice(tally: Tally, message: String) -> BatchUpgradeNotice {
    if tally.failed > 0 {
        BatchUpgradeNotice::Warning(message)
    } else if tally.upgraded > 0 {
        BatchUpgradeNotice::Success(message)
    } else {
        BatchUpgradeNotice::Status(message)
    }
}

fn cache_upgrade_log_parts<'a>(
    track_id: &'a str,
    quality: &'a str,
    reason: Option<NotImprovedReason>,
) -> (&'static str, Vec<(&'a str, &'a str)>) {
    let event = if reason.is_some() {
        "cache_upgrade_not_improved"
    } else {
        "cache_upgraded"
    };
    let mut fields = vec![("track_id", track_id), ("quality", quality)];
    if let Some(reason) = reason {
        fields.push(("reason", reason.as_str()));
    }
    (event, fields)
}

/// 歌词页显示哪首歌的封面，补下载就按哪首取 URL。
///
/// 歌词页用的是 `pending_track.or(queue.current())`（views/lyrics.rs），正在装载、
/// 还没进队列的那首歌也显示它。缓存清理后补原图必须同口径，否则那首歌的大图
/// 补不回来。两处补偿共用这个函数，避免一边改了口径另一边漏掉。
fn current_cover_url(pending: Option<&TrackItem>, queued: Option<&TrackItem>) -> Option<String> {
    // `CoverStore` 里存的和查的都是 trim 过的 key；这里不 trim，淘汰反查
    // 时当前曲目就会跟删除列表对不上，原图不会补回来。
    pending
        .or(queued)
        .map(|track| track.cover.trim().to_string())
}

/// 文件在就发布；文件已删就不发布并放行重试；没下到则保留失败记号。
///
/// 这条复核不能省：死路径会被 `CoverStore` 当成已有封面，歌词页大图再也回不来。
fn settle_original_cover(
    path: Option<PathBuf>,
    color: Option<sodam_core::cover::CoverRgb>,
    file_exists: impl FnOnce(&std::path::Path) -> bool,
) -> CoverOutcome {
    match path {
        Some(path) if file_exists(&path) => CoverOutcome::Ready { path, color },
        Some(_) => CoverOutcome::Vanished,
        None => CoverOutcome::Failed,
    }
}

/// 原图这次没成功（文件没了，或失败一次）后，要不要顺手给当前曲目再排一次。
///
/// 清缓存还在跑时交给 `clear_cache` 的补偿，别和它抢；淘汰删文件时
/// `drop_removed_covers` 反查不到还没发布过的 URL，只能在这里补。
/// 失败重试也走这里：缩略图靠渲染每帧 `want`，原图没有这个口子，
/// 第一次失败后不主动再排，就只剩重试按钮。
fn retry_current_original_cover(
    cache_clearing: bool,
    displayed_cover: Option<&str>,
    url: &str,
) -> bool {
    !cache_clearing && displayed_cover == Some(url)
}

/// 进听歌模式页时要不要自动拉一次。
///
/// 探索卡请求在飞时不叠加。模式失败终态还在时整页不自动重发：断网时每次
/// 进页面都再打一轮就成了请求循环；卡的恢复交给页底那颗「重试加载」。
fn should_auto_load_scene_page(
    cards_empty: bool,
    cards_loading: bool,
    modes: SceneModesState,
) -> bool {
    cards_empty && !cards_loading && !matches!(modes, SceneModesState::Failed)
}

/// 进页要不要为「常用模式」出网（#394）。
///
/// 有内容时只有过期才换新；换新失败过就等用户点重试，免得断网时每次进页都打一轮。
/// 返回 false 不代表页面上没东西：快照在进页之前就已经读进内存了。
fn should_refresh_scene_modes(
    state: SceneModesState,
    refresh_failed: bool,
    saved_at: Option<SystemTime>,
    now: SystemTime,
) -> bool {
    if refresh_failed {
        return false;
    }
    match state {
        SceneModesState::Loading | SceneModesState::Failed => return false,
        SceneModesState::Idle | SceneModesState::Ready => {}
    }
    match saved_at {
        Some(saved_at) => sodam_core::scene_cache::is_stale(saved_at, now),
        // 没拿到过：手上只有种子或者空，必须出网。
        None => true,
    }
}

/// 刷新失败、列表留下之后，请求状态该记成什么。
///
/// 快照 / 服务端结果都是真内容，记 `Ready` 加一句提示就够了；只有本地两格时
/// 记 `Failed`，断网下挡住进页的自动重发，恢复交给页头那颗重试。
fn state_after_failed_refresh(origin: SceneModesOrigin) -> SceneModesState {
    match origin {
        SceneModesOrigin::Seed => SceneModesState::Failed,
        _ => SceneModesState::Ready,
    }
}

/// 后台装载回来的这份结果，还归不归用户此刻在用的东西。
///
/// 用类型不用裸 `bool`：它和 `autoplay` 并排，两个开关在两个调用点上读不出谁是谁。
#[derive(Debug, Clone, Copy)]
pub(crate) enum ViewTakeover {
    /// 用户还在等这一份：换队列、换页面。
    Take,
    /// 用户这期间自己换了页面：整份结果丢掉。
    Keep,
}

/// 这一轮装载的归属票据：要不要接管，以及它对应的是哪一次换队列。
///
/// 两个值总是一起用——判接管本身就要认代数；拆成两个参数只会在调用点上写反。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LoadTicket {
    pub take_over: ViewTakeover,
    pub switch_seq: u64,
}

/// 推荐装载回调手里的三张序号：请求代数、页面快照、换队票。
///
/// 三个值结伴旅行，少一个都会让落账判错；打成一张票防止签名上写反
/// （也压住 clippy 的参数数上限）。
struct RecommendationLoadTicket {
    load_seq: u64,
    load_nav_seq: u64,
    switch_seq: u64,
}

/// 一条签名服务的探测：后台跑时延，把结果写回 `signer_latency`。
///
/// 「全部测速」和单行「测速」都走这一条路径——发起时机不同，探测与回写
/// 必须一模一样，别养出两个版本。
///
/// 阻塞调用放 `background_spawn`，不占 UI 线程；DNS 卡住时由 core 的
/// resolver 在 `DNS_TIMEOUT` 内收手（建连由 `MEASURE_TIMEOUT` 兜底），
/// 不需要 UI 侧再和计时器赛跑。
async fn run_signer_probe(this: gpui::WeakEntity<Root>, cx: &mut gpui::AsyncApp, url: String) {
    let probe_url = url.clone();
    let result = cx
        .background_spawn(async move { sodam_core::signers::measure_signer_latency(&probe_url) })
        .await
        .map(|ms| ms as u64);
    let _ = this.update(cx, |root, cx| {
        root.signer_latency.insert(url, Some(result));
        cx.notify();
    });
}

/// 「全部测速」一波里的并发上限：探测流量自己会在瓶颈链路排队（自拥塞），
/// 并发一高，测出来的就是自己造的延迟。5 条一波足够把「前面卡住、后面干等」
/// 压到一轮超时以内。
const SIGNER_MEASURE_CONCURRENCY: usize = 5;

/// 「全部测速」相邻两次发起的间隔：签名服务是别人的公共服务，别按着打。
/// 放在每次发起之后，波与波的交界也算在内。
const SIGNER_MEASURE_STAGGER: std::time::Duration = std::time::Duration::from_millis(300);

impl Root {
    /// 只收自己那一次切换态，并回答「这次装载还在台上吗」。
    ///
    /// `switching_queue` 是全局一个，谁都能写。清之前必须先认领：这期间用户可能已经
    /// 开了别的加载（歌单 / 听歌模式 / 推荐），那个「正在加载」是他在等的东西，替
    /// 他一撤，页面就先露出旧队列、等新的回来再跳一次。
    ///
    /// 认的是代数不是 origin：同一张听歌模式连点两次，origin 一样但这是两次装载，
    /// 先回来的那次不能把后一次的状态收走。
    ///
    /// 返回假说明代数已经被推走——更晚的装载接手了，或者用户自己换了队
    /// （`play_from`）。这种结果整份作废：队列和页面都不许动，动了盖掉的正是他
    /// 此刻在听的那一份。
    fn clear_own_queue_switch(&mut self, switch_seq: u64) -> bool {
        if self.queue_switch_seq != switch_seq {
            return false;
        }
        self.switching_queue = None;
        true
    }

    /// 用户显式换队：谁还在等的那次切换到此为止。
    ///
    /// `play_from` 换掉队列时不走 `begin_queue_switch`，任何在飞的装载都不是用户此刻
    /// 在等的东西——把代数推一格，那些装载回来就会闭嘴，不会再把队列顶掉。
    /// 退出登录 / 换号清空队列同样走这里，理由一样：那份结果已经不是他要的队列。
    fn abandon_queue_switch(&mut self) {
        self.queue_switch_seq = self.queue_switch_seq.wrapping_add(1);
        self.switching_queue = None;
        // 听歌模式 / 推荐那条路认的是请求序号，请求本身又没有截止时间：序号不推，
        // 被作废的装载回来之前 `loading_recommendation` 一直挂着，「推荐」和「重试」
        // 都会被直接拦掉，什么提示也没有。推两格让它回来就判过期，加载态由这里收。
        self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        self.loading_recommendation = false;
    }

    /// 关掉歌单详情页：在飞的那次详情请求到此为止。
    ///
    /// 推一格代数，晚到的回调认领不到就整份丢掉——退出详情页之后它不许再把这一页
    /// 顶回来，也不许替别人收加载态。退出登录、换号同样走这里：那份曲目属于旧身份。
    fn close_playlist_detail(&mut self) {
        self.open_playlist = None;
        self.playlist_detail_seq = self.playlist_detail_seq.wrapping_add(1);
        self.loading_playlist_detail = false;
    }

    /// 设置页贡献者墙：用 contrib.rocks 的组合图，后台读盘/拉取，状态记在
    /// `ContributorsState` 一处。
    ///
    /// 不用 GitHub API，因此没有 token / 请求配额问题；贡献者增减由服务自动更新。
    ///
    /// `force` 只在用户点击「重试」时为 true；渲染路径一律传 false。
    /// 该不该拉由 `ContributorsState::should_fetch` 一处判定：失败按 10s/30s
    /// 退避，到点后的下一次设置页重绘才真正发起，空闲期不主动唤醒；
    /// 没图时三次用完就停手，设置页每帧重绘也不会再发起请求（#135 的
    /// 请求风暴靠这一条断掉）；有旧图时把次数和截止时间清掉，等一天
    /// 重开一轮；正在请求时不放行，不叠加并发。
    ///
    /// 没图先读盘，盘上的图没满一天直接用；满了先挂旧图再出网，落盘
    /// 在出网那次后台任务里完成。「清空缓存」只删盘上的文件：进程内的
    /// 图照常显示，下一次落盘要等过期重拉成功之后。
    pub fn ensure_contributors(&mut self, cx: &mut Context<Self>, force: bool) {
        if !self.contributors.should_fetch(SystemTime::now(), force) {
            return;
        }
        self.contributors.begin(force);
        if force {
            // 点重试把 attempts 归零后马上通知重绘，把提示语先收起来，不等网络回来。
            cx.notify();
        }
        // 手上已有图（过期重拉、重试）时盘上那份就是手里这张的旧拷贝，
        // 跳过读盘：后台阶段返回 None，只有真读了盘才有 Some。
        let want_disk = self.contributors.image().is_none();
        let disk = cx.background_spawn(async move {
            if want_disk {
                Some(sodam_core::contributors::load_contributors_svg())
            } else {
                None
            }
        });
        cx.spawn(async move |this, cx| {
            let loaded = disk.await;
            let proceed = this.update(cx, |root, cx| match loaded {
                // 盘上这份就是最新的：年龄从 mtime 起算，本轮不出网。
                Some(ContributorsLoad::Fresh(bytes, modified)) => {
                    root.contributors
                        .finish_ok(contributor_image(bytes), modified);
                    cx.notify();
                    false
                }
                // 先把旧图挂出来；在飞标记不动，出网还在这一轮里。
                Some(ContributorsLoad::Stale(bytes, modified)) => {
                    root.contributors
                        .show_cached(contributor_image(bytes), modified);
                    cx.notify();
                    true
                }
                // 盘上没命中。
                Some(ContributorsLoad::Missing) => true,
                // 这次没读盘（手上已有图），直接出网。
                None => true,
            });
            if !matches!(proceed, Ok(true)) {
                return;
            }
            let bytes = cx
                .background_spawn(async {
                    sodam_core::contributors::fetch_and_store_contributors_svg()
                })
                .await;
            let image = bytes.map(contributor_image);
            let _ = this.update(cx, |root, cx| {
                match image {
                    Some(image) => root.contributors.finish_ok(image, SystemTime::now()),
                    // 失败只记账，图留在状态机里不动。
                    None => root.contributors.finish_err(SystemTime::now()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------
    // 签名服务面板（#321）：列表维护、测延时与切换。
    // 红线：token 只写本地配置文件；状态行、日志、错误提示里一律不出现。
    // -------------------------------------------------------------------

    /// 一次签名动作的收尾（PR #348 四审：并入 main 的 settings_writer 队列）。
    ///
    /// 旧的三轮/四审保存队列（signer_save_tail / signer_save_seq /
    /// save_signer_fields / 回滚快照）全部删掉，改由 `settings_writer` 统一负责：
    /// * 只有最新意图落盘：队列同批只留最后一份快照，后到盖先到；快照都在
    ///   界面线程按操作顺序拍，乱序写盘不可能发生；
    /// * 登出后不写回 Cookie：队列写快照时 Cookie 一律取盘上那份（#259），
    ///   登出摘 Cookie 的回执还排在所有已到达的快照之后（#197）；
    /// * 退出刷尾：`flush()` 会等到包括签名改动在内的所有排队写入落盘。
    ///
    /// 因此这里只做两件事：签名输入变了就重建会话并同步上报器；然后把内存
    /// 设置排进队列。`before` 是动作前的镜像（地址, token），用来判断会话
    /// 要不要重建（只加/删非激活服务时不用）。
    fn finish_signer_action(&mut self, before: (&str, &str), cx: &mut Context<Self>) {
        let changed =
            self.settings.signer_url != before.0 || self.settings.signer_token != before.1;
        if changed {
            match self.session.as_mut() {
                Some(session) => session.adopt(&self.settings),
                None => self.session = Some(Session::new(&self.settings)),
            }
            // PlayReporter 持有自己的设置副本、上报时用它重建会话：换服务后
            // 不同步，上报会继续指向旧服务。
            self.play_reporter.apply_settings(self.settings.clone());
        }
        self.settings_writer.schedule(&self.settings);
        cx.notify();
    }

    /// 切换激活签名服务（#321）：改下标 → 归一化（镜像同步）→ 后台落盘 →
    /// 重建会话。切换不强制重登，只在状态行提示一句。点击时按地址解析
    /// （PR #348 二轮审查）：不捕获渲染时下标，外部重载后不会点错服务。
    pub fn set_active_signer(&mut self, url: String, cx: &mut Context<Self>) {
        let Some(index) = self
            .settings
            .signers
            .iter()
            .position(|service| service.url.trim() == url.trim())
        else {
            return;
        };
        // 已经是**运行时实际服务**（镜像字段）就不用切：env 覆盖生效时镜像
        // 可能指向别的服务，这时把保存行选回来是合法操作（PR #348 三轮审查）
        // ——选中即撤销 env 覆盖，env 凭据只在内存、落盘前会被归一化剥掉。
        if url.trim() == self.settings.signer_url.trim() {
            return;
        }
        let before = (
            self.settings.signer_url.clone(),
            self.settings.signer_token.clone(),
        );
        self.settings.active_signer = index;
        // 面板里的显式选择是最高优先级（PR #348 三轮审查）：撤销 env 覆盖
        // 的资格标记与 token 绑定地址（四审 L189），之后的启动/热重载不再拿
        // 环境变量覆盖镜像。切换不强制重登，只在状态行提示一句。
        self.settings.clear_signer_env_selection();
        self.settings.normalize_signers();
        self.finish_signer_action((&before.0, &before.1), cx);
        self.set_status_text(self.tr("签名服务已切换，若播放异常请检查登录状态与设备指纹"));
        cx.notify();
    }

    /// 删除一条签名服务（#321）。内置公共项不可删除。删除会移动下标，
    /// 先按规则调整激活下标再归一化（PR #348 审查意见）：删激活项之前的项
    /// 减一、删的就是激活项回 0、删激活项之后的项保持——否则归一化按移动后
    /// 的下标会把别的服务当成激活项。按地址解析（见 `set_active_signer`）。
    pub fn remove_signer(&mut self, url: String, cx: &mut Context<Self>) {
        let Some(index) = self
            .settings
            .signers
            .iter()
            .position(|service| service.url.trim() == url.trim())
        else {
            return;
        };
        let Some(service) = self.settings.signers.get(index) else {
            return;
        };
        if sodam_core::Settings::is_builtin_signer(&service.url) {
            return;
        }
        // 兜底：列表里的条目今天都过了校验、展示名必然是主机名；这里仍过一遍
        // 词典，是防将来列表里出现脏条目时把中文占位原样打出来。
        let removed_name = self
            .language
            .localized_or_raw(sodam_core::signers::signer_display_name(&service.url));
        let removed_url = service.url.trim().to_string();
        // 编辑前的运行时镜像：归一化不能替用户换掉正在用的服务（四审 L335）。
        let effective = (
            self.settings.signer_url.clone(),
            self.settings.signer_token.clone(),
        );
        // 删除 + 下标重映射收口在 core 纯函数里（PR #348 三轮审查）：规则
        // 单点维护、场景矩阵有单测，归一化按地址重定位激活项。
        let (signers, active) = sodam_core::signers::remove_signer_entry(
            self.settings.signers.clone(),
            self.settings.active_signer,
            index,
        );
        self.settings.signers = signers;
        self.settings.active_signer = active;
        self.settings
            .normalize_signers_after_edit((&effective.0, &effective.1), Some(removed_url.as_str()));
        self.finish_signer_action((&effective.0, &effective.1), cx);
        self.set_status("已删除签名服务 {}", &[removed_name]);
        cx.notify();
    }

    /// 添加（或为同址服务补填）token（#321）。地址经共享校验（https 任意主机、
    /// http 仅环回，与 `HttpSignature::sign` 的拒绝语义一致）；校验与保存失败的
    /// 情况都不清表单（PR #348 二轮审查），成功后才清。
    pub fn add_signer(
        &mut self,
        url: String,
        token: String,
        form_seq: u64,
        cx: &mut Context<Self>,
    ) {
        let url = url.trim().to_string();
        let token = token.trim().to_string();
        if let Err(key) = sodam_core::signers::validate_signer_url(&url) {
            self.set_status_text(self.tr(key));
            cx.notify();
            return;
        }
        // 兜底：地址刚过校验、展示名必然是主机名；这里仍过一遍词典，与删除、
        // 面板显示保持一致——将来出现脏条目时不会把中文占位原样打出来。
        let name = self
            .language
            .localized_or_raw(sodam_core::signers::signer_display_name(&url));
        // 编辑前的运行时镜像：加一条服务不该把 env 选中的生效服务换掉（四审 L335）。
        let effective = (
            self.settings.signer_url.clone(),
            self.settings.signer_token.clone(),
        );
        // 改的正是**正在用的那台**（含 env 接管时）：显式凭据修改，env 覆盖
        // 到此为止（四审 L1218）。在移动 `url` 之前判定。
        let edits_effective = effective.0.trim() == url;
        // 同址只更新 token，但**空白 token 绝不静默覆盖已保存的 token**（PR #348
        // 五轮 L2210）：正在生效的服务若需鉴权，清空等于当场掉凭据。同址 + 空
        // token 直接拒绝，让用户显式填写新 token；新地址的 token 仍可为空。
        let existed = match sodam_core::signers::upsert_signer_entry(
            &mut self.settings.signers,
            &url,
            &token,
        ) {
            Ok(sodam_core::signers::UpsertOutcome::Updated) => true,
            Ok(sodam_core::signers::UpsertOutcome::Appended) => false,
            Err(key) => {
                self.set_status_text(self.tr(key));
                cx.notify();
                return;
            }
        };
        // 改的正是**正在用的那台**（含 env 接管时）：这是显式的凭据修改，env
        // 覆盖到此为止（四审 L1218）——否则新 token 永远不生效，用户以为改了
        // 却没换成。其余情况照旧保留 env 覆盖（四审 L335）。
        if edits_effective && !token.is_empty() {
            // env 生效但不在列表、或改的正是运行中的那台：先把激活项指到这条，
            // 再撤销 env 资格并归一化——否则归一化按旧激活下标切回旧服务，新
            // token 不生效（PR #348 五轮 L491）。
            if let Some(index) = self
                .settings
                .signers
                .iter()
                .position(|service| service.url.trim() == url)
            {
                self.settings.active_signer = index;
            }
            self.settings.clear_signer_env_selection();
            self.settings.normalize_signers();
        } else {
            self.settings
                .normalize_signers_after_edit((&effective.0, &effective.1), None);
        }
        // 写队列没有逐笔回执（并入 settings_writer 后：失败走状态行、下次保存
        // 自动重试），表单在校验通过且已进内存后就清，只清**自己这代提交**
        // 的草稿：A 提交后用户已开始输 B 时不清掉 B 的输入。
        if self.signer_form_seq == form_seq {
            self.signer_url_field.clear();
            self.signer_token_field.clear();
        }
        self.finish_signer_action((&effective.0, &effective.1), cx);
        if existed {
            self.set_status("已更新签名服务 {}", &[name]);
        } else {
            self.set_status("已添加签名服务 {}", &[name]);
        }
        cx.notify();
    }

    /// 「添加服务」表单提交（Enter 或「添加」按钮，#321）：校验失败保留输入
    /// 让用户改；清空表单推迟到保存成功（见 `add_signer`）。
    pub(crate) fn submit_signer_form(&mut self, cx: &mut Context<Self>) {
        let url = self.signer_url_field.text().trim().to_string();
        let token = self.signer_token_field.text().trim().to_string();
        if let Err(key) = sodam_core::signers::validate_signer_url(&url) {
            self.set_status_text(self.tr(key));
            cx.notify();
            return;
        }
        // 提交即占一代：保存成功回调清表单前先核对代际，避免清掉用户
        // 在等待期间开始输入的新草稿（PR #348 三轮审查）。
        self.signer_form_seq = self.signer_form_seq.wrapping_add(1);
        let form_seq = self.signer_form_seq;
        self.add_signer(url, token, form_seq, cx);
    }

    /// 「全部测速」：手动触发，按列表顺序分波测，一波最多
    /// `SIGNER_MEASURE_CONCURRENCY` 条，相邻两次发起隔 `SIGNER_MEASURE_STAGGER`。
    /// 同一波内的探测并发跑，全部落定才开下一波；每个服务各自走
    /// `signer_latency` 的在测去重（在测中不重复发起），失败的行标「失败」
    /// 但不中断其余服务；全部结束后解除进行中，期间再次点击直接忽略。
    ///
    /// 分波而不是一条一条等：前面几条慢或没反应时，后面的行不用干等满整轮。
    /// 波宽与错峰的取法见两个常量的注释。
    ///
    /// DNS 卡住在 `DNS_TIMEOUT` 内失败，建连由 `MEASURE_TIMEOUT` 兜底；
    /// 不再靠 UI 侧计时器竞速。
    pub fn measure_all_signers(&mut self, cx: &mut Context<Self>) {
        if self.signer_bulk_testing {
            return;
        }
        let urls: Vec<String> = self
            .settings
            .signers
            .iter()
            .map(|service| service.url.trim().to_string())
            .collect();
        if urls.is_empty() {
            return;
        }
        self.signer_bulk_testing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            // 分波：一波最多 SIGNER_MEASURE_CONCURRENCY 条，波内并发、波间串行。
            // 简单到一眼能看懂，不引入信号量或调度器。
            for wave in urls.chunks(SIGNER_MEASURE_CONCURRENCY) {
                let mut probes = Vec::with_capacity(wave.len());
                for url in wave {
                    // 该服务的行先进入「测速中…」，测完一拍回写；已在测的跳过。
                    let skip = this
                        .update(cx, |root, cx| {
                            let in_flight = matches!(root.signer_latency.get(url), Some(None));
                            if !in_flight {
                                root.signer_latency.insert(url.clone(), None);
                                cx.notify();
                            }
                            in_flight
                        })
                        .unwrap_or(true);
                    if !skip {
                        // 每个任务各持一份弱引用：外层的 `this` 后面还要用，
                        // 不能让第一个任务把它移走。
                        let task_this = this.clone();
                        let probe_url = url.clone();
                        probes.push(cx.spawn(async move |cx| {
                            run_signer_probe(task_this, cx, probe_url).await
                        }));
                        // 发起之后留一拍：测的是别人的公共服务，别按着打。放在
                        // 这里（含一波的最后一条），下一波的第一条也就自然错开了；
                        // 跳过（已在测）的行没有发起，不该白等这一拍。
                        cx.background_executor().timer(SIGNER_MEASURE_STAGGER).await;
                    }
                }
                // 同一波全部落定再开下一波，同时在飞的不超过波宽，收尾也干净。
                for probe in probes {
                    probe.await;
                }
            }
            let _ = this.update(cx, |root, cx| {
                root.signer_bulk_testing = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// 测一条签名服务的延时（#321）：手动触发，同一地址在测中不重复发起，
    /// 不自动轮询、不并发轰炸。结果缓存在会话内（`signer_latency`），不落盘。
    /// 探测在后台线程跑，阻塞不占 UI；DNS 解析由 core 的 resolver 限时。
    pub fn measure_signer_latency(&mut self, url: String, cx: &mut Context<Self>) {
        let url = url.trim().to_string();
        if url.is_empty() || matches!(self.signer_latency.get(&url), Some(None)) {
            return;
        }
        self.signer_latency.insert(url.clone(), None);
        cx.notify();
        cx.spawn(async move |this, cx| run_signer_probe(this, cx, url).await)
            .detach();
    }

    /// 一键恢复内置公共签名服务（#321）：两台内置项（默认服务、社区公共服务）
    /// 都重置为出厂地址与内置 token；不改变激活项，除非内置项本来不在场
    /// （归一化会补回）。
    pub fn restore_builtin_signer(&mut self, cx: &mut Context<Self>) {
        let before = (
            self.settings.signer_url.clone(),
            self.settings.signer_token.clone(),
        );
        // 恢复内置（PR #348 五轮 L652）：core 方法先用改前状态判定 env override，
        // 避免把本动作刚替换掉的旧镜像 token 当成 override 还原回去。
        self.settings.restore_builtin_signers();
        self.finish_signer_action((&before.0, &before.1), cx);
        self.set_status_text(self.tr("已恢复内置签名服务"));
        cx.notify();
    }

    /// 预取队列接下来几首到本地缓存（只落盘，不动界面状态）。
    ///
    /// 保持「拉完再播」的简单架构不变，但把等待时间提前吃掉：
    /// 当前曲目一开播，就在后台把接下来几首下好；切歌时命中缓存直接播。
    ///
    /// * 预取数量：`SODAM_PREFETCH_COUNT`（默认 3）；
    /// * 并发上限：`SODAM_PREFETCH_CONCURRENCY`（默认 2，避免签名服务/网络压力）；
    /// * 已缓存 / 正在预取 / 正在装载的曲目跳过，继续看更后面的。
    ///
    /// 触发点：装载成功、切音质、「下一首播放」，以及心跳每 ~5s 的巡检
    /// （后者自动覆盖 append/remove 等队列变更，不必逐个调用点补）。
    pub(crate) fn spawn_prefetch(&mut self, cx: &mut Context<Self>) {
        // 全局故障期间整条管线挂起：巡检每 5 秒仍会路过这里，但一次请求都不发。
        // 冷却到期由心跳在未落闸的巡检里轮询，这里只问闸开没开。
        if !self.prefetch_gate.allows() {
            return;
        }
        let log = log_outlet::enabled(LogLevel::Debug, LogTopic::Prefetch);
        // 这一轮预取使用同一个时刻判断冷却，避免逐首重采样把同一批候选判成不同状态。
        let cooldown_now = std::time::Instant::now();
        // 这次请求属于哪一份登录凭据：回来时若已经换过（重新登录 / 退出），
        // 失败结论属于旧身份，不能用来挂起刚恢复的管线。
        let auth_epoch = self.auth_epoch;
        // 这一轮预取用的是哪台签名服务（四审 diff 外 Major）：旧服务回来的失败
        // 不能挂起刚恢复的管线，也不能把签名错误挂到界面上。
        let request_signer = (
            self.settings.signer_url.clone(),
            self.settings.signer_token.clone(),
        );
        let ahead = prefetch_ahead_count();
        let max_inflight = prefetch_concurrency().max(1);
        let account_is_vip = self.account.as_ref().map(|a| a.vip);
        let candidates: Vec<TrackItem> = self
            .queue
            .peek_ahead(ahead)
            .iter()
            .map(|track| (*track).clone())
            .collect();
        if candidates.is_empty() {
            if log {
                log_event(
                    LogLevel::Debug,
                    LogTopic::Prefetch,
                    "queue_ahead_empty",
                    &[],
                );
            }
            return;
        }
        for next in candidates {
            if self.prefetch_inflight.len() >= max_inflight {
                break;
            }
            // 已确认当前账号放不出来的曲目不再预取：那只是在为已知结论重复打网络。
            // 集合作废（账号 / 会员状态变化）后才重新参与。
            if self.unplayable.is_unavailable(&next.id) {
                if log {
                    log_event(
                        LogLevel::Debug,
                        LogTopic::Prefetch,
                        "skip_unplayable",
                        &[("track_id", next.id.as_str())],
                    );
                }
                continue;
            }
            // 已经在缓存里就不用再排（继续看更后面的：多首预取的意义）
            if let Some(session) = &self.session {
                if session.is_cached(&next.id) {
                    if log {
                        log_event(
                            LogLevel::Debug,
                            LogTopic::Prefetch,
                            "skip_cached",
                            &[("track_id", next.id.as_str())],
                        );
                    }
                    continue;
                }
            }
            // 正在预取 / 正在装载（播放下载中）的曲目不重复排
            if self.prefetch_inflight.contains(&next.id)
                || self
                    .pending_track
                    .as_ref()
                    .map(|track| track.id == next.id)
                    .unwrap_or(false)
            {
                continue;
            }
            // 失败过的曲目只做 60 秒冷却：这张表刻意不区分可重试性，也不留永久条目。
            // 按曲目结论已进不可播集合，全局故障已挂管线；能走到这里的只剩抖动、限流
            // 与无法归类的失败——等一个冷却周期，比给单首留一张永不过期的黑名单更符合
            // #112 的意图。
            if self
                .prefetch_cooldown_since
                .get(&next.id)
                .is_some_and(|failed_at| prefetch_cooldown_active(*failed_at, cooldown_now))
            {
                continue;
            }
            if log {
                log_event(
                    LogLevel::Debug,
                    LogTopic::Prefetch,
                    "start",
                    &[
                        ("track_id", next.id.as_str()),
                        ("title", next.title.as_str()),
                    ],
                );
            }
            self.prefetch_inflight.insert(next.id.clone());
            let settings = self.settings.clone();
            // 每首各带一份发起时的签名身份（下面的闭包按值捕获）。
            let request_signer = request_signer.clone();
            let track = next.clone();
            let work_track = track.clone();
            let result = cx.background_spawn(async move {
                Session::new(settings).download_to_cache(&work_track, account_is_vip)
            });
            cx.spawn(async move |this, cx| {
                let outcome = result.await;
                if log {
                    if let Ok(cached) = &outcome {
                        log_event(
                            LogLevel::Debug,
                            LogTopic::Prefetch,
                            "done",
                            &[
                                ("track_id", track.id.as_str()),
                                ("quality", cached.quality.as_str()),
                            ],
                        );
                    }
                }
                if let Err(failure) = &outcome {
                    // 预取失败不该只在开发期可见：它决定切歌时是秒开还是干等。
                    let detail = failure.to_string();
                    log_event(
                        LogLevel::Warn,
                        LogTopic::Prefetch,
                        "failed",
                        &[("track_id", track.id.as_str()), ("detail", detail.as_str())],
                    );
                }
                let _ = this.update(cx, |root, cx| {
                    // 只删自己的：避免早先的完成回执误清后来排的曲目（单槽时代踩过）
                    root.prefetch_inflight.remove(&track.id);
                    match &outcome {
                        Ok(_) => {
                            root.prefetch_cooldown_since.remove(&track.id);
                        }
                        Err(failure) => {
                            // 这次请求跨过一次登录变更：结论属于旧身份，既不挂起
                            // 已经恢复的管线，也不写回已作废的不可播集合。
                            if root.auth_epoch != auth_epoch
                                || root.settings.signer_url != request_signer.0
                                || root.settings.signer_token != request_signer.1
                            {
                                if log {
                                    log_event(
                                        LogLevel::Debug,
                                        LogTopic::Prefetch,
                                        "stale_after_auth_change",
                                        &[("track_id", track.id.as_str())],
                                    );
                                }
                                return;
                            }
                            let now = std::time::Instant::now();
                            match prefetch_failure_route(failure) {
                                PrefetchFailureRoute::PerTrack => {
                                    // 按曲目类失败不挂管线：结论只关于这一首，进不可播集合，
                                    // 后面的歌照常排；集合本身也会让这首不再被预取。
                                    // 标记要立刻出现在各列表里：心跳只在播放中刷新，
                                    // 预取失败后停着不动时也得让用户看到结论。
                                    root.unplayable.record_failure(&track.id, failure);
                                    cx.notify();
                                }
                                PrefetchFailureRoute::Suspend => {
                                    // 全局故障挂起整条管线（只在真的挂上时写一行日志）。
                                    root.suspend_prefetch(failure);
                                }
                                PrefetchFailureRoute::Cooldown => {
                                    // 抖动 / 限流 / 无法归类的失败只影响这一首：60 秒冷却，
                                    // 不做永久记录，也不随 `retryability` 改变含义。
                                    note_prefetch_cooldown(
                                        &mut root.prefetch_cooldown_since,
                                        &track.id,
                                        now,
                                    );
                                }
                            }
                        }
                    }
                });
            })
            .detach();
        }
    }

    /// 播放装载遇到全局故障时同样挂起预取管线。
    ///
    /// 装载这条路先看见了故障，预取没理由继续巡检。按曲目类与抖动类不挂：
    /// 前者只进不可播集合，后者有逐曲冷却。
    fn suspend_prefetch(&mut self, failure: &PlaybackFailure) {
        let Some(class) = self
            .prefetch_gate
            .suspend_for(failure, std::time::Instant::now())
        else {
            return;
        };
        log_prefetch_suspension(class);
    }

    /// 启动期配置回存失败正常情况下由托盘拍报告；退出等待期间不消费，留给退出状态。
    pub(crate) fn report_startup_persist_result(&mut self, cx: &mut Context<Self>) {
        if self.quit_gate.is_saving() {
            return;
        }
        let Some(failure) = self.settings_writer.take_startup_error() else {
            return;
        };
        self.report_settings_failure(failure, cx);
    }

    fn report_settings_failure(&mut self, failure: WriteFailure, cx: &mut Context<Self>) {
        let text = match failure.kind {
            FailureKind::Startup => STARTUP_SAVE_TEXT,
            FailureKind::QueueStopped => QUEUE_STOPPED_TEXT,
            FailureKind::Settings => SAVE_TEXT,
        };
        let message = self.tr(text).to_string();
        self.notify_error_once("settings-save-failed", message);
        cx.notify();
    }

    fn wake_heartbeat(&mut self) {
        let _ = self.heartbeat_wake_tx.try_send(());
    }

    /// UI 心跳：热档 200ms，空闲 1s；空闲拍只跑尾巴活。
    pub(crate) fn start_heartbeat(
        cx: &mut Context<Self>,
        mut wake_rx: futures_channel::mpsc::Receiver<()>,
    ) {
        cx.spawn(async move |this, cx| {
            const HOT: std::time::Duration = std::time::Duration::from_millis(200);
            const IDLE: std::time::Duration = std::time::Duration::from_secs(1);
            const PREFETCH_PATROL: std::time::Duration = std::time::Duration::from_secs(5);
            const CACHE_MAINTENANCE: std::time::Duration = std::time::Duration::from_secs(60);
            enum Waited {
                Timer,
                Signal,
                Closed,
            }
            let mut probe = LoopProbe::new("heartbeat");
            let mut interval = HOT;
            loop {
                let sleep = cx.background_executor().timer(interval);
                let waited = futures_lite::future::or(
                    async {
                        sleep.await;
                        Waited::Timer
                    },
                    async {
                        if wake_rx.next().await.is_some() {
                            Waited::Signal
                        } else {
                            Waited::Closed
                        }
                    },
                )
                .await;
                match waited {
                    Waited::Timer => probe.tick(),
                    Waited::Signal => probe.check(),
                    Waited::Closed => break,
                }
                let mut next_interval = IDLE;
                let updated = this.update(cx, |root, cx| {
                    probe.app_entry();
                    let snap = root.engine.snapshot();
                    probe.engine_snapshot();
                    root.play_reporter.observe(&snap);

                    let new_finished = finished_event_is_current(
                        snap.finished_seq,
                        snap.seek_seq,
                        &mut root.last_finished_seq,
                        &mut root.last_seek_seq,
                    );
                    let new_error = snap.error_seq != root.last_error_seq;
                    let loading =
                        root.pending_track.is_some() || root.pending_engine_load.is_some();
                    let engine_error_unshown = !snap.error.is_empty()
                        && !snap.track_id.is_empty()
                        && root.playback_error.as_deref() != Some(snap.error.as_str());
                    let engine_error_cleared = new_error && snap.error.is_empty();
                    let hot = snap.playing
                        || root.playing
                        || loading
                        || (snap.finished && new_finished)
                        || new_error;
                    if hot {
                        if root.pending_engine_load == Some(snap.load_seq) {
                            root.pending_engine_load = None;
                            root.pending_track = None;
                            root.playing = snap.playing;
                            cx.notify();
                        }
                        if root.pending_track.is_none() && engine_error_unshown {
                            root.playing = false;
                            root.playback_error = Some(snap.error.clone());
                            root.engine_error_shown = Some(snap.error.clone());
                            let message = root.language.engine_error(&snap.error);
                            root.notify_error_once("playback-engine-failed", message);
                            cx.notify();
                        }
                        // 引擎把错误清掉了（例如重配成功）：只收掉自己写到播放栏的那条，
                        // 别误伤同一位置上的播放失败/落闸提示。
                        if engine_error_cleared
                            && clear_shown_engine_error(
                                &mut root.engine_error_shown,
                                &mut root.playback_error,
                            )
                        {
                            cx.notify();
                        }
                        if snap.playing || root.pending_track.is_some() {
                            cx.notify();
                        }
                        let progress = AttemptProgress::of(&snap, root.progress_token);
                        if progress.recovered() {
                            root.consecutive_failures = 0;
                            root.progress_token = None;
                        }
                        // 封顶时继续翻歌等于替用户决定再试几首。
                        let should_advance = new_finished && !root.playback_halted;
                        if snap.finished && should_advance && root.pending_track.is_none() {
                            if root.queue.mode == PlayMode::RepeatOne {
                                // 单曲循环只重播，不能换成跳不可播的下一首。
                                root.advance_next(false, cx);
                            } else {
                                // 自动续播也先查不可播集合，避免重复打网络。
                                root.auto_advance_track(cx);
                            }
                        }
                    }

                    // 装载期产生的错误等 loading 退出后再消费。
                    let defer_error =
                        new_error && root.pending_track.is_some() && engine_error_unshown;
                    if new_error && !defer_error {
                        root.last_error_seq = snap.error_seq;
                    }
                    if root.round_exhausted.is_some() && root.has_playable_ahead() {
                        root.clear_round_exhaustion();
                    }
                    // 先判退出刷尾，避免把保存失败的提示在退出几秒里取走扔掉。
                    if !root.quit_gate.is_saving() {
                        if let Some(failure) = root.settings_writer.take_error() {
                            root.report_settings_failure(failure, cx);
                        }
                    }
                    // 音量 / EQ 拖动停手够久就补一次落盘，但不结束手势（#185 的兜底）：
                    // 丢了松手事件也不会漏写这次拖动，按住停一下再拖也照常接着算。
                    let drag_now = std::time::Instant::now();
                    let volume_due = root.volume_drag.flush_due(drag_now);
                    let eq_due = root.eq_drag.flush_due(drag_now);
                    if volume_due || eq_due {
                        root.save_settings();
                    }
                    // 预取巡检按真实时间算间隔，不数心跳拍子，队列增删不会把巡检往后拖；
                    // 落闸期间跳过，撤闸后第一拍立刻补跑。
                    let now = std::time::Instant::now();
                    if now.saturating_duration_since(root.last_prefetch_patrol) >= PREFETCH_PATROL
                        && !root.playback_halted
                    {
                        root.last_prefetch_patrol = now;
                        log_prefetch_resume(root.prefetch_gate.expire_cooldown(now));
                        root.prefetch_cooldown_since
                            .retain(|_, failed_at| prefetch_cooldown_active(*failed_at, now));
                        root.spawn_prefetch(cx);
                    }
                    // 下载记账把占用推过九成时不等 60 秒那一拍：每拍只比一次数字，
                    // 真要跑的时候决策函数还会再确认一遍。
                    let cache_limits = root.cache_maintenance_limits();
                    if sodam_core::cache_check::ledger_pressure(
                        root.cache_mark.as_ref(),
                        cache_limits,
                        sodam_core::cache::pending_audio_bytes(),
                    ) {
                        root.maintain_cache_from_ledger(cx);
                    } else if now.saturating_duration_since(root.last_cache_check)
                        >= CACHE_MAINTENANCE
                    {
                        root.last_cache_check = now;
                        // 被挡下的强制请求由决策函数记着，这一拍按到期规则问一句就行。
                        root.check_cache_maintenance(cx);
                    }
                    root.load_more_recommendation(false, cx);
                    next_interval =
                        if hot || root.volume_drag.scrubbing() || root.eq_drag.scrubbing() {
                            HOT
                        } else {
                            IDLE
                        };
                });
                if updated.is_err() {
                    break;
                }
                interval = next_interval;
            }
        })
        .detach();
    }

    /// 歌词逐字高亮节拍：demo 样张 16ms；走字由帧回调驱动，这里只排下一次叫醒；
    /// 空闲时按需睡，没有窗口时睡 1s。
    pub(crate) fn start_lyrics_ticker(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            const HOT: std::time::Duration = std::time::Duration::from_millis(16);
            const NO_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);
            let mut probe = LoopProbe::new("lyrics");
            let mut was_playing = false;
            loop {
                probe.tick();
                let has_window = cx.update(|cx| !cx.windows().is_empty());
                probe.app_entry();
                let (interval, notify) = if has_window {
                    match this.update(cx, |root, _cx| {
                        probe.app_entry();
                        if root.nav != Nav::Lyrics {
                            return (LYRICS_TICK_IDLE, false);
                        }
                        if root.lyrics_demo_position.is_some() {
                            return (HOT, true);
                        }
                        if root.lyrics_scroll_animating() {
                            return (LYRICS_TICK_IDLE, false);
                        }
                        probe.engine_snapshot();
                        let snapshot = root.engine.snapshot();
                        if !root.lyrics_match_snapshot(&snapshot) {
                            was_playing = false;
                            return (LYRICS_TICK_IDLE, false);
                        }
                        // 暂停→播放的那一拍要记住：渲染侧可能已经跑过一帧（读到的还是
                        // 暂停快照），走字的帧链没起来。这里必须补一次叫醒。
                        //
                        // 两个来源缺一不可：`lyrics_resume_pending` 是 `toggle_play` 在
                        // 按下播放时留的标记（连点暂停/播放也不会漏），`was_playing` 覆盖
                        // 换曲后引擎自己开始播的情况。
                        let resumed = lyrics_resumed(
                            snapshot.playing,
                            root.lyrics_resume_pending,
                            was_playing,
                        );
                        was_playing = snapshot.playing;
                        if !snapshot.playing {
                            return (LYRICS_TICK_IDLE, false);
                        }
                        root.lyrics_resume_pending = false;
                        let revealing = root
                            .lyrics_active
                            .and_then(|index| root.lyrics.get(index))
                            .is_some_and(|line| {
                                line_undergoing_reveal(line, root.lyrics_position_seconds)
                            });
                        // 下面这条"当前行"判定用**快照**位置，不用渲染侧存的位置：后者可能
                        // 停在行尾之前，拿它判会漏掉"下一句已经开始"，那一句就得等主心跳
                        // 才点亮。
                        let current = sodam_core::models::active_line_index(
                            &root.lyrics,
                            snapshot.position_seconds,
                        );
                        let active_line_changed = current != root.lyrics_active;
                        let next_start = root
                            .lyrics
                            .iter()
                            .map(|line| line.start_seconds())
                            .filter(|start| *start > snapshot.position_seconds)
                            .fold(f64::INFINITY, f64::min);
                        let next_start = next_start.is_finite().then_some(next_start);
                        lyrics_tick_plan(
                            revealing,
                            resumed,
                            snapshot.position_seconds,
                            next_start,
                            active_line_changed,
                        )
                    }) {
                        Ok(value) => value,
                        Err(_) => break,
                    }
                } else {
                    (NO_WINDOW, false)
                };
                if notify
                    && this
                        .update(cx, |_root, cx| {
                            probe.app_entry();
                            cx.notify();
                        })
                        .is_err()
                {
                    break;
                }
                cx.background_executor().timer(interval).await;
            }
        })
        .detach();
    }

    /// 打开抽屉时把滚动位置锚到「正在播放」这一行。
    pub fn anchor_queue_scroll(&self) {
        let row = crate::ui::player_bar::now_playing_slot(self);
        self.queue_scroll
            .scroll_to_item(row, gpui::ScrollStrategy::Center);
    }

    /// 从队列移除某一首（右键菜单）。正在播放的那首不允许移除：
    /// 它还挂在引擎上，移除后「队列当前项」与「实际在播」会分叉。
    pub fn remove_from_queue(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == self.queue.index() {
            self.queue_menu = None;
            let message = self
                .tr("正在播放的曲目不能从队列移除，可直接点「下一首」")
                .to_string();
            self.notify_warning_once("remove-current-track", message);
            cx.notify();
            return;
        }
        if self.queue.remove(index).is_some() {
            self.queue_menu = None;
            self.sync_queue_cache();
            cx.notify();
        }
    }

    /// 队列变化后刷新快照（抽屉渲染只读它，不再每帧 to_vec）。
    pub(crate) fn sync_queue_cache(&mut self) {
        let revision = self.queue.revision();
        if self.queue_cache.0 != revision {
            self.queue_cache = (revision, Arc::new(self.queue.tracks().to_vec()));
        }
    }

    /// 设置音质**意图**（`auto` = 不设上限）。换档后按新意图预取下一首，
    /// 当前这首不重载：中途断开已取到的流不划算，也与主流客户端一致。
    pub fn set_quality(&mut self, quality: &str, cx: &mut Context<Self>) {
        let intent = sodam_core::quality::QualityIntent::parse(quality);
        self.settings.set_quality_intent_by_user(&intent);
        // 会话只认会话输入：换档后立刻重建会话，缓存文件按档位命名，
        // 界面新档、会话旧档错开就会互相找不到。
        if let Some(session) = self.session.as_mut() {
            session.adopt(&self.settings);
        }
        // 落盘排进后台队列：连点几档也只写一次盘（#259）。
        // 与以前「写盘成功才算数」不同：这里先认新档位，真写失败时状态行会补一句没保存上，
        // 本次运行照常用新档。
        self.save_settings();
        // 普通操作反馈走状态行：确认「选了哪一档、什么时候生效」就够了，
        // 不值得再弹一条抢注意力的全局提示（见 #83）。
        let label = crate::ui::player_bar::quality_label(intent.as_setting(), self.language);
        let message = self.localized("音质已设为 {}，从下一首生效", &[label]);
        self.set_status_text(message);
        // 切档后按新意图重新预取下一首（正在播的这首不受影响）
        self.spawn_prefetch(cx);
        self.quality_menu = None;
        // 与 `set_detailed_logs` 一致：动作自己发一次重绘，不靠入口顺手带。
        cx.notify();
    }

    /// 设置页「音频输出方式」：立即写配置并重建输出，从原位置续播，不重建会话。
    #[cfg(target_os = "linux")]
    pub fn set_audio_backend(&mut self, backend: &str, cx: &mut Context<Self>) {
        self.settings.audio_backend = backend.to_string();
        sodam_core::audio_config::apply(
            &mut self.settings.audio_backend,
            &mut self.settings.audio_sample_rate,
        );
        self.engine.reconfigure_audio();
        self.save_settings();
        let label =
            match sodam_core::audio_config::parse_backend(Some(&self.settings.audio_backend)) {
                sodam_core::audio_config::BackendChoice::Auto => self.tr("自动"),
                sodam_core::audio_config::BackendChoice::PipeWire => self.tr("PipeWire"),
                sodam_core::audio_config::BackendChoice::Alsa => self.tr("ALSA"),
            };
        let message = self.localized(
            "音频输出设置已保存：{}；失败时保留当前输出并提示",
            &[label.to_string()],
        );
        self.set_status_text(message);
        cx.notify();
    }

    /// 设置页「输出采样率」：立即写配置并重建输出，从原位置续播，不重建会话。
    pub fn set_audio_sample_rate(&mut self, rate: u32, cx: &mut Context<Self>) {
        self.settings.audio_sample_rate = rate;
        sodam_core::audio_config::apply(
            &mut self.settings.audio_backend,
            &mut self.settings.audio_sample_rate,
        );
        self.engine.reconfigure_audio();
        self.save_settings();
        let rate = self.settings.audio_sample_rate;
        let label = if rate.is_multiple_of(1000) {
            format!("{} kHz", rate / 1000)
        } else {
            format!("{:.1} kHz", rate as f64 / 1000.0)
        };
        let message = self.localized(
            "输出采样率设置已保存：{}；失败时保留当前输出并提示",
            &[label],
        );
        self.set_status_text(message);
        cx.notify();
    }

    /// 设置页「详细日志」开关：写进配置并即时生效，重启后保持。
    pub fn set_detailed_logs(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.detailed_logs = enabled;
        log_outlet::set_global_detailed(enabled);
        // 详细日志不算会话输入，会话不用同步；落盘排进后台队列。
        self.save_settings();
        let message = if enabled {
            self.tr("已开启详细日志：六个话题都会记到 DEBUG，重启后保持")
        } else {
            self.tr("已关闭详细日志：回到 INFO，环境变量仍然有效")
        };
        // 同上：开关就在设置页上，一句状态行确认即可，不弹全局提示。
        self.set_status_text(message);
        cx.notify();
    }

    /// EQ 设置改动后的统一收尾：推给引擎、落盘、写状态行并重绘。
    fn commit_eq_change(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.engine.set_eq(&self.settings.eq);
        self.save_settings();
        self.set_status_text(message);
        cx.notify();
    }

    /// 切换预设（内置 / 自定义）后的状态行：按切换前开关与未保存状态拼后缀。
    fn eq_switch_message(
        &self,
        label: String,
        was_enabled: bool,
        was_unsaved_custom: bool,
    ) -> String {
        match (was_enabled, was_unsaved_custom) {
            (true, false) => self.localized("已切换到预设：{}", &[label]),
            (true, true) => self.localized("已切换到预设：{}（未保存的修改已丢弃）", &[label]),
            (false, false) => self.localized("已开启均衡器并切换到预设：{}", &[label]),
            (false, true) => self.localized(
                "已开启均衡器并切换到预设：{}（未保存的修改已丢弃）",
                &[label],
            ),
        }
    }

    /// 选中预设后的统一收尾：自动开启均衡器、拼状态行并落盘。
    fn commit_eq_preset_switch(
        &mut self,
        label: String,
        was_enabled: bool,
        was_unsaved_custom: bool,
        cx: &mut Context<Self>,
    ) {
        self.settings.eq.set_enabled(true);
        let message = self.eq_switch_message(label, was_enabled, was_unsaved_custom);
        self.commit_eq_change(message, cx);
    }

    /// 设置页「开启均衡器」开关：只改 `enabled`，保留曲线与预设。
    pub fn set_eq_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.eq.set_enabled(enabled);
        let message = if enabled {
            self.tr("已开启均衡器")
        } else {
            self.tr("已关闭均衡器（曲线保留）")
        };
        self.commit_eq_change(message, cx);
    }

    /// 设置页内置预设 chip：复制预设曲线、自动开启均衡器并落盘。
    pub fn select_eq_builtin(&mut self, id: &str, cx: &mut Context<Self>) {
        let was_enabled = self.settings.eq.enabled;
        let was_unsaved_custom = crate::ui::eq::shows_unsaved_custom_pill(&self.settings.eq);
        let Some(preset) = self.settings.eq.select_builtin(id) else {
            return;
        };
        let label = self.tr(preset.label_key).to_string();
        self.commit_eq_preset_switch(label, was_enabled, was_unsaved_custom, cx);
    }

    /// 设置页自定义预设「设为当前」：复制曲线、自动开启均衡器并落盘。
    pub fn select_eq_custom(&mut self, id: u32, cx: &mut Context<Self>) {
        let was_enabled = self.settings.eq.enabled;
        let was_unsaved_custom = crate::ui::eq::shows_unsaved_custom_pill(&self.settings.eq);
        let Some(label) = self
            .settings
            .eq
            .custom_presets
            .iter()
            .find(|preset| preset.id == id)
            .map(|preset| crate::ui::eq::custom_preset_display_name(self.language, preset))
        else {
            return;
        };
        if !self.settings.eq.select_custom(id) {
            return;
        }
        self.commit_eq_preset_switch(label, was_enabled, was_unsaved_custom, cx);
    }

    /// 设置页「保存为自定义预设」/「另存为新预设」：每次保存新建一条，不改开关。
    pub fn save_eq_custom(&mut self, cx: &mut Context<Self>) {
        if let Some(block) = crate::ui::eq::custom_save_block(&self.settings.eq) {
            let message = match block {
                crate::ui::eq::CustomSaveBlock::Limit => {
                    self.tr("最多保存 20 个自定义预设；删掉一个再保存")
                }
                crate::ui::eq::CustomSaveBlock::IdsExhausted => {
                    self.tr("自定义预设编号已用尽，无法再保存")
                }
            };
            self.set_status_text(message);
            cx.notify();
            return;
        }
        let was_saved_custom = self.settings.eq.preset_custom_id().is_some();
        // custom_save_block 已经检查过上限与编号耗尽，这里不会失败。
        let Some(id) = self.settings.eq.save_custom() else {
            return;
        };
        let name = crate::ui::eq::custom_preset_auto_name(self.language, id);
        let message = if was_saved_custom {
            self.localized("已另存为自定义预设：{}", &[name])
        } else {
            self.localized("已保存自定义预设：{}", &[name])
        };
        self.commit_eq_change(message, cx);
    }

    /// 设置页自定义预设「删除」：不弹窗、立即删；删当前保留曲线并回退。
    pub fn delete_eq_custom(&mut self, id: u32, cx: &mut Context<Self>) {
        let Some(label) = self
            .settings
            .eq
            .custom_presets
            .iter()
            .find(|preset| preset.id == id)
            .map(|preset| crate::ui::eq::custom_preset_display_name(self.language, preset))
        else {
            return;
        };
        let was_current = self.settings.eq.preset_custom_id() == Some(id);
        self.settings.eq.delete_custom(id);
        let message = if !was_current {
            self.localized("已删除自定义预设：{}", &[label])
        } else if self.settings.eq.preset == "flat" {
            self.localized("已删除自定义预设：{}；已恢复平直", &[label])
        } else {
            self.localized("已删除自定义预设：{}；曲线保留", &[label])
        };
        self.commit_eq_change(message, cx);
    }

    /// 自定义预设列表「显示全部 / 收起」：只改内存里的展开态，不落盘。
    pub(crate) fn toggle_eq_custom_list(&mut self, cx: &mut Context<Self>) {
        self.eq_custom_list_expanded = !self.eq_custom_list_expanded;
        cx.notify();
    }

    /// 设置页「恢复平直」：只把当前 10 段归零、`preset = "flat"`，
    /// 保留开关状态和自定义预设；已经平直时只提示、不改配置。
    pub fn reset_eq_flat(&mut self, cx: &mut Context<Self>) {
        if self.settings.eq.preset == "flat" && self.settings.eq.bands.is_all_zero() {
            self.set_status_text(self.tr("当前已是平直"));
            cx.notify();
            return;
        }
        let enabled = self.settings.eq.enabled;
        self.settings.eq.reset_flat();
        let message = if enabled {
            self.tr("已恢复平直")
        } else {
            self.tr("已恢复平直（均衡器仍关闭）")
        };
        self.commit_eq_change(message, cx);
    }

    /// 按比例跳转播放位置（0.0~1.0）。
    pub fn seek_fraction(&mut self, fraction: f32) {
        let snapshot = self.engine.snapshot();
        if snapshot.duration_seconds <= 0.0 {
            return;
        }
        let target = snapshot.duration_seconds * fraction.clamp(0.0, 1.0) as f64;
        self.engine.seek(target);
        // seek 已同步更新引擎快照。保留上次渲染的行号，让 render 识别切句，
        // 等新句放大后的布局完成再定位，不能沿用旧字号的行高。
        self.lyrics_position_anchor = None;
    }

    /// 歌词行只能定位渲染它的那次装载。切歌到下一帧之间仍可能收到旧行的点击。
    pub(crate) fn seek_lyric(&mut self, load_seq: u64, seconds: f64) {
        if self.lyrics_seek_load != Some(load_seq)
            || self.switching_queue.is_some()
            || self.pending_track.is_some()
            || self.pending_engine_load.is_some()
            || !self
                .queue
                .current()
                .is_some_and(|track| track.id == self.lyrics_track_id)
        {
            return;
        }
        if self
            .engine
            .seek_for_track(&self.lyrics_track_id, load_seq, seconds)
        {
            self.lyrics_position_anchor = None;
        }
    }

    /// 设置音量（0.0~1.0）。
    pub fn set_volume(&mut self, volume: f32) {
        self.settings.set_volume(volume);
        self.engine.set_volume(self.settings.volume);
        // 拖滑条时每动一下就排一份整份快照太浪费：拖动中先不落盘，
        // 松手（或退出）时再补一次整份落盘；停手够久的落盘兜底在心跳里（flush_due）。
        if !self.volume_drag.touch(std::time::Instant::now()) {
            self.save_settings();
        }
    }

    /// 键盘快捷键调音量：按一次 ±步长（5%），夹在 0~1 两端不环绕。
    ///
    /// 走 `set_volume`（引擎输出、配置落盘、静音前音量记忆都在那条路径里）；
    /// 越界和 NaN 由 `Settings::set_volume` 自己夹，这里不再手算一遍。
    /// 连发由系统按键重复驱动，不做节流，冲到端点就停。
    /// 补一次 notify 是因为暂停时心跳不重绘。
    pub fn adjust_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.set_volume(self.settings.volume + delta);
        cx.notify();
    }

    /// 把窗口 x 换成滑条轨道上的 0~1 比例。轨道宽高由画布测量，拿不到就没法换算。
    ///
    /// `thumb` 是滑块直径：可移动行程是「轨道宽 − 直径」，分子也要先扣掉半个滑块，
    /// 这样按在滑块中心时比例正好等于当前值，第一帧不跳（#377）。
    fn track_fraction(
        slot: &Arc<std::sync::Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
        x: f32,
        thumb: f32,
    ) -> Option<f32> {
        let (left, width) = slot.lock().ok().and_then(|value| {
            value.map(|rect| (f32::from(rect.left()), f32::from(rect.size.width)))
        })?;
        sodam_core::drag_session::slider_fraction(left, width, x, thumb)
    }

    /// 在音量条上按下：开始一次拖动会话，并把音量挪到按下的位置。
    ///
    /// 只有这里会开启会话——在别处长按拖进来不会触发，于是音量不会跟着乱跳（#379）。
    pub(crate) fn begin_volume_drag(&mut self, x: f32) {
        self.volume_drag.begin(std::time::Instant::now());
        self.wake_heartbeat();
        if let Some(ratio) = Self::track_fraction(&self.volume_track_bounds, x, VOLUME_THUMB) {
            self.set_volume(ratio);
        }
    }

    /// 音量拖动收尾（松手 / 拖出 / 失焦）：补排一次落盘；重复调用只生效一次。
    /// 返回这次是否真的收尾了一个手势。
    pub(crate) fn finish_volume_drag(&mut self) -> bool {
        let unsaved = self.volume_drag.unsaved();
        let active = self.volume_drag.finish();
        if unsaved {
            self.save_settings();
        }
        active
    }

    /// 在 EQ canvas 上按下：开始一次拖动会话，并把按到的频段挪到指针 y。
    ///
    /// 关闭态、旁路段、x 落在画布外都不开始；按下时捕获画布位置，拖动中只用它。
    pub(crate) fn begin_eq_drag(&mut self, x: f32, y: f32) {
        let Some(bounds) = self.eq_bounds.lock().ok().and_then(|value| *value) else {
            return;
        };
        let Some(band) = self.eq_drag_band_at(bounds, x) else {
            return;
        };
        self.eq_drag_bounds = Some(bounds);
        self.eq_drag_band = Some(band);
        self.eq_drag.begin(std::time::Instant::now());
        self.wake_heartbeat();
        let db = crate::ui::eq::gain_at_bounds(bounds, y);
        self.set_eq_band(band, db);
    }

    /// 这次按在画布上的 x 能不能拖：关闭态 / 旁路段 / x 出画布都返回 `None`。
    fn eq_drag_band_at(&self, bounds: gpui::Bounds<gpui::Pixels>, x: f32) -> Option<usize> {
        let sample_rate = self.engine.eq_snapshot().decoder_sample_rate;
        crate::ui::eq::draggable_band_at(self.settings.eq.enabled, sample_rate, bounds, x)
    }

    /// 拖动中改某段增益：量化后同值不调 `set_band`（不把内置预设切成 `custom`）；
    /// 值变了才推引擎并记一次拖动改动，拖动中不落盘，未拖动时直接保存。
    pub(crate) fn set_eq_band(&mut self, band: usize, db: f32) -> bool {
        if !crate::ui::eq::apply_band_gain(&mut self.settings.eq, band, db) {
            return false;
        }
        self.engine.set_eq(&self.settings.eq);
        if !self.eq_drag.touch(std::time::Instant::now()) {
            self.save_settings();
        }
        true
    }

    /// EQ 拖动收尾（松手 / 切页 / 退出）：结束手势并清掉锁定的频段与画布位置；
    /// 有未落盘改动就补排一次落盘。返回这次是否真的收尾了一个手势。
    pub(crate) fn finish_eq_drag(&mut self) -> bool {
        let unsaved = self.eq_drag.unsaved();
        let active = self.eq_drag.finish();
        self.eq_drag_band = None;
        self.eq_drag_bounds = None;
        if unsaved {
            self.save_settings();
        }
        active
    }

    /// EQ 拖动打断（失焦 / 关窗 / 隐藏）：EQ 没有预览，打断也保留当前值并保存。
    pub(crate) fn abort_eq_drag(&mut self) -> bool {
        self.finish_eq_drag()
    }

    /// 在进度条上按下：开始一次拖动会话，只更新预览、不 seek。
    ///
    /// 只有这里会开启会话——在别处长按拖进来不会触发，进度条不会跟着跳（#379）。
    pub(crate) fn begin_progress_drag(&mut self, x: f32) {
        // 加载中的曲目进度条不可拖，进度也没意义。
        if self.pending_track.is_some() {
            return;
        }
        self.progress_drag.begin(std::time::Instant::now());
        // 进度条的滑块是贴着已播段右端走的 3px 小点，扣不扣半径都不影响手感，
        // 所以传 0 沿用原来的换算。
        if let Some(fraction) = Self::track_fraction(&self.progress_track_bounds, x, 0.0) {
            self.progress_preview = Some(fraction);
        }
    }

    /// 结束进度拖动会话：`commit` 为真就按最后预览位置提交一次 seek，否则只丢预览。
    /// 返回这次是否真有拖动会话。
    fn end_progress_drag(&mut self, commit: bool) -> bool {
        if !self.progress_drag.finish() {
            return false;
        }
        if let Some(fraction) = self.progress_preview.take() {
            if commit && self.pending_track.is_none() {
                self.seek_fraction(fraction);
            }
        }
        true
    }

    /// 进度拖动收尾（松手）：按最后位置提交一次 seek，并清掉预览。
    pub(crate) fn finish_progress_drag(&mut self) -> bool {
        self.end_progress_drag(true)
    }

    /// 进度拖动打断（失焦 / 关窗 / 隐藏）：只丢预览，不 seek。
    fn cancel_progress_drag(&mut self) -> bool {
        self.end_progress_drag(false)
    }

    /// 作废进度预览：清掉预览值，**同时结束进度拖动会话**。
    ///
    /// 换歌 / 切队列时用：只清 `progress_preview` 不结束会话的话，之后的鼠标移动会又把
    /// 预览写回来，松手时还把 seek 用到新曲目上（拖动中途换歌就会这样）。
    fn drop_progress_preview(&mut self) {
        self.progress_preview = None;
        self.progress_drag.finish();
    }

    /// 音量与 EQ 的收尾（都补落盘）；进度不在这里，由调用方决定 seek 还是丢预览。
    fn finish_persisted_drags(&mut self, finish_eq_drag: fn(&mut Self) -> bool) -> bool {
        let volume = self.finish_volume_drag();
        let eq = finish_eq_drag(self);
        volume || eq
    }

    /// 一次左键拖动收尾：音量 / EQ 补落盘、进度提交 seek。松手 / 拖出共用（失焦 / 关窗走 abort）。
    ///
    /// 返回这次是否真的收尾了一个会话，调用方据此决定要不要重绘。
    pub(crate) fn finish_slider_drags(&mut self) -> bool {
        let persisted = self.finish_persisted_drags(Self::finish_eq_drag);
        let progress = self.finish_progress_drag();
        persisted || progress
    }

    /// 退出 / 关窗前把音量与 EQ 的未落盘拖动补排进写队列（进度不落盘）。
    pub(crate) fn finish_pending_drag_writes(&mut self) {
        self.finish_persisted_drags(Self::finish_eq_drag);
    }

    /// 打断式收尾（失焦 / 关窗 / 隐藏）：音量 / EQ 补落盘，进度只丢预览、**不 seek**。
    ///
    /// 和「松手」的 [`Self::finish_slider_drags`] 分开：被中途打断不该把播放位置跳到
    /// 预览处；只有真正松开鼠标才提交 seek。
    pub(crate) fn abort_slider_drags(&mut self) -> bool {
        let persisted = self.finish_persisted_drags(Self::abort_eq_drag);
        let progress = self.cancel_progress_drag();
        persisted || progress
    }

    /// 左键拖动滑条时续跟：起点必须落在滑条上（`begin_*_drag` 已置位），
    /// 这里用当前窗口 x / y 更新值。返回是否有值变化。
    pub(crate) fn drag_sliders_move(&mut self, x: f32, y: f32) -> bool {
        let mut changed = false;
        if self.volume_drag.scrubbing() {
            if let Some(ratio) = Self::track_fraction(&self.volume_track_bounds, x, VOLUME_THUMB) {
                self.set_volume(ratio);
                changed = true;
            }
        }
        if self.progress_drag.scrubbing() {
            if let Some(fraction) = Self::track_fraction(&self.progress_track_bounds, x, 0.0) {
                self.progress_preview = Some(fraction);
                changed = true;
            }
        }
        if self.eq_drag.scrubbing() {
            if let (Some(bounds), Some(band)) = (self.eq_drag_bounds, self.eq_drag_band) {
                if crate::ui::eq::x_in_bounds(bounds, x) {
                    let sample_rate = self.engine.eq_snapshot().decoder_sample_rate;
                    if crate::ui::eq::band_draggable(self.settings.eq.enabled, sample_rate, band) {
                        let db = crate::ui::eq::gain_at_bounds(bounds, y);
                        if self.set_eq_band(band, db) {
                            changed = true;
                        }
                    }
                }
            }
        }
        changed
    }

    /// 这次按下该保留谁的拖动会话：落点在哪条滑条上就留谁。
    ///
    /// 返回 `(收不收音量, 收不收进度, 收不收 EQ)`：没被按到的那条（可能是上一次丢松手后的残留）
    /// 收掉，被按到的交给它自己的 `on_mouse_down` 开新会话。`None` 表示那条轨道还没量到
    /// 位置，按「不在它上面」处理。
    fn slider_press_keep(
        volume: Option<gpui::Bounds<gpui::Pixels>>,
        progress: Option<gpui::Bounds<gpui::Pixels>>,
        eq: Option<gpui::Bounds<gpui::Pixels>>,
        pos: gpui::Point<gpui::Pixels>,
    ) -> (bool, bool, bool) {
        let on_volume = volume.is_some_and(|bounds| bounds.contains(&pos));
        let on_progress = progress.is_some_and(|bounds| bounds.contains(&pos));
        // 画布 bounds 可能因滚动压在播放条下面；按下播放条时先收掉残留 EQ 会话。
        let on_eq = !on_volume && !on_progress && eq.is_some_and(|bounds| bounds.contains(&pos));
        (!on_volume, !on_progress, !on_eq)
    }

    /// 根元素上的鼠标移动统一入口：中键拖动、左键滑条续跟都在这里分派。
    pub(crate) fn on_root_mouse_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button == Some(gpui::MouseButton::Middle) {
            self.middle_drag_move(f32::from(event.position.y), window, cx);
        } else {
            self.finish_middle_drag();
        }
        if event.pressed_button == Some(gpui::MouseButton::Left) {
            if self.drag_sliders_move(f32::from(event.position.x), f32::from(event.position.y)) {
                cx.notify();
            }
        } else if self.abort_slider_drags() {
            // 左键已经松开却没收到 up（例如在别处松开）：这里兜一次收尾。
            // 当作「被打断」，进度只丢预览、不 seek，免得偶发悬停把播放位置带跑。
            cx.notify();
        }
    }

    /// 根元素上的左键按下：落点在哪条滑条 / EQ 画布上就保留那条的会话，其余若还挂着
    /// （上一次丢了松手的残留）就收掉——音量 / EQ 补落盘、进度只清预览不 seek。
    pub(crate) fn on_root_left_press(
        &mut self,
        pos: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let volume = self
            .volume_track_bounds
            .lock()
            .ok()
            .and_then(|value| *value);
        let progress = self
            .progress_track_bounds
            .lock()
            .ok()
            .and_then(|value| *value);
        let eq_bounds = self.eq_bounds.lock().ok().and_then(|value| *value);
        let eq = if self.nav == Nav::Settings {
            eq_bounds.filter(|bounds| self.eq_drag_band_at(*bounds, f32::from(pos.x)).is_some())
        } else {
            None
        };
        let (finish_volume, cancel_progress, finish_eq) =
            Self::slider_press_keep(volume, progress, eq, pos);
        let mut changed = false;
        if finish_volume && self.finish_volume_drag() {
            changed = true;
        }
        if cancel_progress && self.cancel_progress_drag() {
            changed = true;
        }
        if finish_eq && self.finish_eq_drag() {
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// 根元素上的左键松开：收尾三个拖动会话（音量 / EQ 落盘、进度提交 seek）。
    pub(crate) fn on_root_left_release(&mut self, cx: &mut Context<Self>) {
        if self.finish_slider_drags() {
            cx.notify();
        }
    }

    /// 挂上窗口激活观察：窗口一失焦就把当时拖着的滑条 / EQ 会话收掉。
    ///
    /// 用平台事件而不是 render 判断：窗口最小化 / 藏进托盘后可能不再刷帧，靠 render 判
    /// 「激活→失焦」会漏掉；这里由平台直接回调。每个新窗口打开时重挂，旧句柄随之丢弃。
    pub(crate) fn watch_window_activation(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        self.activation_sub = Some(cx.observe_window_activation(window, |root, window, cx| {
            if root.finish_drags_on_deactivate(window.is_window_active()) {
                cx.notify();
            }
        }));
    }

    /// 失焦那一刻才收尾滑条 / EQ 拖动；窗口仍激活就什么都不做。抽出来便于单测。
    pub(crate) fn finish_drags_on_deactivate(&mut self, window_active: bool) -> bool {
        if window_active {
            false
        } else {
            self.abort_slider_drags()
        }
    }

    /// 静音 / 恢复。以设置中的即时值判断，快速连点不依赖音频线程的回执时机。
    pub fn toggle_mute(&mut self) {
        self.settings.toggle_mute();
        self.engine.set_volume(self.settings.volume);
        self.save_settings();
    }

    pub(crate) fn set_cache_limit_mb(&mut self, mb: u64, cx: &mut Context<Self>) {
        self.settings.audio_cache_limit_mb = mb.clamp(1024, 1024 * 1024);
        self.save_settings();
        self.maintain_cache_now(cx);
        cx.notify();
    }

    /// 心跳与启动用：按到期规则问一句；欠着补跑的话，这一拍就补。
    pub(crate) fn check_cache_maintenance(&mut self, cx: &mut Context<Self>) {
        self.run_cache_maintenance(MaintenanceTrigger::Due, cx);
    }

    /// 用户改了缓存上限这种必须立刻收口的场合：跳过到期判定。
    pub(crate) fn maintain_cache_now(&mut self, cx: &mut Context<Self>) {
        self.run_cache_maintenance(MaintenanceTrigger::Forced, cx);
    }

    /// 下载记账说占用越过了九成：不等例行检查，马上看一次盘。
    pub(crate) fn maintain_cache_from_ledger(&mut self, cx: &mut Context<Self>) {
        self.run_cache_maintenance(MaintenanceTrigger::Ledger, cx);
    }

    fn cache_maintenance_limits(&self) -> sodam_core::cache::MaintenanceLimits {
        sodam_core::cache::MaintenanceLimits::from_mb(
            self.settings.audio_cache_limit_mb,
            sodam_core::cache::COVER_LIMIT_MB,
        )
    }

    fn run_cache_maintenance(&mut self, trigger: MaintenanceTrigger, cx: &mut Context<Self>) {
        let limits = self.cache_maintenance_limits();
        // 挡路、到期、欠账、越线都由 `cache_check` 给结论，这里只照着做。
        // 心跳那行的 `ledger_pressure` 预检只决定这一拍走 Ledger 还是 Due，
        // 用的是同一个判据函数；真要跑时 `ask` 会按同样的输入再确认一次。
        let decision = self.cache_check.ask(MaintenanceAsk {
            trigger,
            // 批量升级期间不收缩缓存：被淘汰的正好是还没轮到的那几首，剩下的会一个接一个
            // 以「文件已被删」失败。巡检每 60 秒一拍，等批量收尾再收。
            blockers: Blockers {
                running: self.cache_maintenance_running,
                clearing: self.cache_clearing,
                upgrading: self.batch_upgrading,
            },
            mark: self.cache_mark.as_ref(),
            limits,
            // 账本增量由这里读、传进去：判断那边不碰全局原子，测试才好造数。
            pending_audio: sodam_core::cache::pending_audio_bytes(),
            now: std::time::SystemTime::now(),
        });
        // Skip 和 Defer 这一拍都不跑：Defer 的欠账 `ask` 已经记下了。
        if decision != MaintenanceDecision::Run {
            return;
        }
        self.cache_maintenance_running = true;
        self.cache_summary_request_seq = self.cache_summary_request_seq.wrapping_add(1);
        let stats_seq = self.cache_summary_request_seq;
        let limit = self.settings.audio_cache_limit_mb;
        // 在渲染线程采样「最近显示时间」：UI 命中内存缓存时不碰磁盘，mtime 只代表
        // 最后下载/落盘，只有这份快照能说明用户最近还在看。后台只拿值，不持实体、不碰 UI。
        // 只在真要跑一轮时采：按到期规则跳过的那些拍子不该在 UI 线程上分配这张表。
        let last_seen = crate::ui::cover_cache::shown_snapshot(cx);
        if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
            let sampled = last_seen.len().to_string();
            log_event(
                LogLevel::Debug,
                LogTopic::App,
                "cover_last_seen_sample",
                &[("paths", sampled.as_str())],
            );
        }
        let work = cx.background_spawn(async move {
            // 一轮维护：音频树、封面树各只扫一次，配额淘汰、暂存清扫、统计都吃
            // 同一份盘点结果；旧格式残留的进程内首轮清扫也在里面。
            let report = sodam_core::cache::maintain(limits, &last_seen);
            let mark = report.mark(std::time::SystemTime::now());
            // 落盘失败不影响这轮结论：最坏下次启动多扫一轮。
            let _ = sodam_core::cache::save_mark(&mark);
            (report, mark)
        });
        cx.spawn(async move |this, cx| {
            let (report, mark) = work.await;
            let _ = this.update(cx, |root, cx| {
                root.cache_maintenance_running = false;
                root.cache_mark = Some(mark);
                // 旧扫描晚到不能把新数字盖回旧值（#248）。统计落了再顺手补设置页的预估：
                // 未登录启动直接停在设置页，不走 `on_nav_changed`，这条是它唯一的算预估机会。
                let mut changed = false;
                if root.cache_summary_request_seq == stats_seq {
                    let summary = report.summary();
                    changed |= root.cache_summary != summary;
                    root.cache_summary = summary;
                    if root.nav == Nav::Settings {
                        root.refresh_upgrade_estimate(cx);
                    }
                } else {
                    // 这次统计被更新的扫描抢先作废，但这轮维护已经删过文件；
                    // 那个更新的扫描可能是在删之前读的盘，重扫一次，别等下一拍。
                    root.refresh_cache_stats(cx);
                }
                // 只同步这次真被淘汰的封面路径，不在主线程上全表扫盘。
                changed |= !report.removed_covers.is_empty();
                root.drop_removed_covers(&report.removed_covers, cx);
                if root.settings.audio_cache_limit_mb != limit {
                    root.maintain_cache_now(cx);
                }
                // 数字没变、也没删任何文件时不必重绘：一轮空 notify 会把整窗口的
                // 布局和封面命中都白跑一遍。
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 淘汰删了磁盘上的封面后，同步清掉内存里指向它们的路径映射。
    ///
    /// 只处理 `removed` 里的文件路径，按 value 精确反查 URL——缩略图和原图各查各的，
    /// 只删了缩略图就不动原图映射。清掉缩略图那笔账后，渲染发现缺图会重新排队；
    /// 当前曲目的原图被删时直接补一次下载，歌词页没有原图的自动入队口子，
    /// 不等它自己回来。
    pub(crate) fn drop_removed_covers(&mut self, removed: &[PathBuf], cx: &mut Context<Self>) {
        if removed.is_empty() {
            return;
        }
        // 淘汰到回调之间下载可能把文件重建回来。还活着的路径不当成被删，
        // 否则刚下好的封面会被误清。（exists 只对命中内存表的那几条调用。）
        let thumb_urls = self
            .cover_store
            .paths_handle()
            .urls_for_removed_paths(removed, |path| !path.exists());
        let original_urls = self
            .cover_store
            .originals_handle()
            .urls_for_removed_paths(removed, |path| !path.exists());
        if thumb_urls.is_empty() && original_urls.is_empty() {
            return;
        }
        // 各清各的账：缩略图靠渲染发现缺图重新 want，原图没有这个口子，
        // 当前曲目被清到时显式补一次。
        self.cover_store
            .forget_thumbnail(thumb_urls.iter().map(String::as_str));
        if original_urls.is_empty() {
            return;
        }
        self.cover_store
            .forget_original(original_urls.iter().map(String::as_str));
        // 歌词页显示的是 pending_track.or(queue.current())，补下载也得按同一个口径，
        // 不然正在装载、还没进队列的那首歌原图被淘汰后不会补回来。
        let current_cover = current_cover_url(self.pending_track.as_ref(), self.queue.current());
        if let Some(url) = current_cover {
            if original_urls.contains(&url) {
                self.ensure_original_cover(&url, cx);
            }
        }
    }

    /// 清缓存后补下当前曲目的原图。
    ///
    /// 已完成结果的作废由调用方先做 `clear_completed()`；这里只负责把当前曲目
    /// 重新排进 pump。缩略图靠渲染每帧重新 want 自愈，原图没有这个口子，清完缓存
    /// 必须显式补一次，否则歌词页大图停在占位图。口径跟歌词页一致：
    /// `pending_track.or(queue.current())`。
    ///
    /// 此刻还在下载的那张不打断：完成时按文件在不在照常落账（#250），
    /// 落完要是文件也没了再补排，不会同一张并发下两遍。
    pub(crate) fn restore_current_original_cover(&mut self, cx: &mut Context<Self>) {
        let Some(url) = current_cover_url(self.pending_track.as_ref(), self.queue.current()) else {
            return;
        };
        self.cover_store.retry_original_after_release(&url);
        self.ensure_original_cover(&url, cx);
    }

    pub(crate) fn clear_cache(&mut self, cx: &mut Context<Self>) {
        if self.cache_clearing {
            return;
        }
        // 批量升级期间清缓存，剩下的每一首都会以「文件已被删」失败，结尾还报成功。
        // 直接拦住：先取消批量，或者等它跑完再清。已经点过取消的另说一句——
        // 那时 `batch_upgrading` 要等这一首跑完才落假，再让人「先取消」等于让他干等。
        if self.batch_upgrading {
            let message = if self.batch_upgrade_cancel {
                self.tr("正在停止批量升级，等这一首跑完再清缓存")
            } else {
                self.tr("批量升级进行中，请先取消再清空缓存")
            };
            self.notify_warning_once("cache-clear-blocked", message);
            cx.notify();
            return;
        }
        self.cache_clearing = true;
        let work = cx.background_spawn(async { sodam_core::audio::clear_cache() });
        cx.spawn(async move |this, cx| {
            let report = work.await;
            let _ = this.update(cx, |root, cx| {
                root.cache_clearing = false;
                // 文件已清理，已完成的结果作废；排队 / 在飞保留，免得同一张下两遍。
                root.cover_store.clear_completed();
                // 文件没了，升级去重表也跟着作废，同一首能重新跑一次。
                root.cache_upgrade_attempted.clear();
                // 已完成结果的作废由上面的 `clear_completed()` 完成；
                // 原图没有渲染期自动入队口子，这里只补排当前曲目。
                root.restore_current_original_cover(cx);
                root.prepare_carousel(cx);
                // 读不全时没看到的文件清不掉，别报成「清干净了」；按 UI-SPEC 走警告。
                // 有目录被拒时被拒的那个没动，剩下的照常清，所以 `removed` 可能不是 0；
                // 提示按被拒优先，读不全的信息落在「可能没清干净」里。
                if report.refused > 0 {
                    let message = root.localized(
                        "已清理缓存：{} 个文件；有个别缓存目录清不掉，可能没清干净",
                        &[report.removed.to_string()],
                    );
                    root.notify_warning_once("cache-clear", message);
                } else if report.incomplete {
                    let message = root.localized(
                        "已清理缓存：{} 个文件；有缓存文件暂时读不到，可能没清干净",
                        &[report.removed.to_string()],
                    );
                    root.notify_warning_once("cache-clear", message);
                } else {
                    let message =
                        root.localized("已清理缓存：{} 个文件", &[report.removed.to_string()]);
                    root.notify_success_once("cache-clear", message);
                }
                // 盘上的快照已经删了：内存里这份还能显示，但下一次进页要重新拉，
                // 否则会以为还有 6 小时的新鲜期；上一轮的失败提示也一并收掉，
                // 不然清完缓存还是不给自动重拉（#394）。
                root.scene_modes_obtained_at = None;
                root.scene_modes_refresh_failed = false;
                // 还在路上的读盘也作废：它读的是清之前的盘，回来会把旧内容和
                // 旧的新鲜度装回去。
                root.scene_modes_preload_seq = root.scene_modes_preload_seq.wrapping_add(1);
                root.scene_modes_preload_pending = false;
                if root.scene_modes_state == SceneModesState::Failed {
                    root.scene_modes_state = SceneModesState::Idle;
                }
                root.resume_scene_modes_after_cache_clear(cx);
                root.refresh_cache_stats(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 用系统文件管理器打开诊断日志目录。
    pub fn open_log_directory(&mut self, cx: &mut Context<Self>) {
        apply_external_open(cx, log_directory_open_target());
    }

    /// 只删除诊断日志文件；音频与封面缓存不在同一目录，保持原样。
    pub(crate) fn clear_diagnostic_logs(&mut self, cx: &mut Context<Self>) {
        if self.log_clearing {
            return;
        }
        self.log_clearing = true;
        let work = cx.background_spawn(async {
            sodam_core::log_outlet::global().map(|outlet| outlet.clear_logs())
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.log_clearing = false;
                match result {
                    Some(Err(err)) => {
                        let message = root.failure_text(
                            "清除诊断日志失败",
                            &err,
                            "清除诊断日志失败，文件可能被其他程序占用",
                        );
                        root.notify_error_once("log-clear-failed", message);
                    }
                    _ => {
                        let message = root.tr("已清除诊断日志").to_string();
                        root.notify_success_once("log-clear", message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 跳到队列中的某一首并播放。
    pub fn jump_in_queue(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(track) = self.queue.tracks().get(index).cloned() else {
            return;
        };
        // 用户点了「接下来」里已知不可播的那一首：不跳、不重打网络，原地给原因。
        if self.block_explicit_play(&track, cx) {
            return;
        }
        if log_outlet::enabled(LogLevel::Debug, LogTopic::Player) {
            let index = index.to_string();
            log_event(
                LogLevel::Debug,
                LogTopic::Player,
                "queue_jump",
                &[("index", index.as_str())],
            );
        }
        if self.queue.jump(index).is_some() {
            // 用户主动点了当前队列里的歌：放弃还在飞的换队，别让晚到的结果抢回去。
            if self.switching_queue.is_some() {
                self.abandon_queue_switch();
            }
            self.sync_queue_cache();
            self.start_track(true, cx);
        }
    }

    /// 二维码反复被判过期时，两轮自动换码之间至少隔这么久；比这更密说明不是用户没来得及扫，
    /// 而是服务端在连续拒绝新码，继续换只是白打网络（#353）。
    const LOGIN_REFRESH_MIN_GAP: std::time::Duration = std::time::Duration::from_secs(30);

    /// 一轮弹层里最多自动换几张码：一张约 3 分钟，3 张差不多 10 分钟还没扫，
    /// 就该让用户自己决定，而不是开着窗继续打建码请求。
    const LOGIN_MAX_AUTO_RENEWALS: u8 = 3;

    /// 拿一次换码额度：还够就返回用掉之后的张数，用完返回 `None`。
    ///
    /// 调用点要点两件事：拿不到 `Some` 就落失败态，拿到的数写回 `Root::login_renewals`。
    /// 领和记缺一步额度就永远是满的；这两行由 `start_login_retires_the_previous_poll_task`
    /// 的源码守卫检查是否还在。
    fn take_renewal(renewals: u8) -> Option<u8> {
        (renewals < Self::LOGIN_MAX_AUTO_RENEWALS).then_some(renewals.saturating_add(1))
    }

    /// 用户主动重开登录（点重试、从设置页打开弹层）：换码额度和刹车一起清零。
    ///
    /// 和自动换码共用 `start_login` 会出事：自动换码自己也走这条路，
    /// 一旦在里面清零，「30 秒内连着换就停手」永远触发不了。
    pub fn restart_login(&mut self, cx: &mut Context<Self>) {
        self.login_renewals = 0;
        self.login_refreshed_at = None;
        // 弹窗刚打开：让渲染把焦点收进弹窗一次（见 Root::render 的 modal_focus_pending）。
        self.modal_focus_pending = true;
        self.start_login(cx);
    }

    /// 创建二维码并在后台轮询扫码状态；成功后写入 Cookie。
    ///
    /// 只给同模块的两条路用：用户重开走 [`Self::restart_login`]，过期自动换码用
    /// [`Self::take_renewal`] 领额度。收成私有，外头就没有绕开额度的口子。
    fn start_login(&mut self, cx: &mut Context<Self>) {
        let language = self.language;
        let settings = self.settings.clone();
        // 换一张码就是换代：上一轮还在跑的轮询任务从这一刻起作废，回写一律丢弃（#353）。
        self.login_epoch = self.login_epoch.wrapping_add(1);
        let login_epoch = self.login_epoch;
        self.login = LoginState::Loading;
        cx.notify();

        let create_settings = settings.clone();
        let create =
            cx.background_spawn(async move { Session::new(create_settings).create_qr_login() });
        cx.spawn(async move |this, cx| {
            let created = match create.await {
                Ok(created) => created,
                Err(err) => {
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != login_epoch {
                            return;
                        }
                        root.login = LoginState::Failed(root.failure_text(
                            "创建二维码失败",
                            &err,
                            REMOTE_TEXT,
                        ));
                        let status = language
                            .text("创建二维码失败，可点「重新获取二维码」重试")
                            .to_string();
                        root.set_status_text(status);
                        cx.notify();
                    });
                    return;
                }
            };
            let matrix = match sodam_core::login::qr_matrix(&created.scan_url) {
                Ok(matrix) => matrix,
                Err(err) => {
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != login_epoch {
                            return;
                        }
                        root.login = LoginState::Failed(root.failure_text(
                            "二维码编码失败",
                            &err,
                            RETRY_TEXT,
                        ));
                        cx.notify();
                    });
                    return;
                }
            };
            let token = created.token.clone();
            let expires_at = created.expire_time;
            let _ = this.update(cx, |root, cx| {
                if root.login_epoch != login_epoch {
                    return;
                }
                root.login = LoginState::Waiting {
                    matrix,
                    token: token.clone(),
                    status: language.text("等待扫码…").to_string(),
                    expires_at,
                    need_second_verify: false,
                    verify_window: VerifyWindowState::NotRequested,
                };
                root.set_status_text(language.text("请用汽水音乐 App 扫码并确认").to_string());
                cx.notify();
            });
            let expires_at_text = expires_at.to_string();
            log_event(
                LogLevel::Info,
                LogTopic::App,
                "login_qr_created",
                &[("expires_at", expires_at_text.as_str())],
            );

            // 轮询：libresoda 内部有 2.5s 最小间隔 + 5s 限流冷却，这里 3s 一次足够温和
            // 二次验证窗口只自动拉起一次（失败也不重试，用户可关掉重开登录流程）；
            // 完成后轮询自动领取结果
            let mut verify_window = VerifyWindowState::NotRequested;
            let opened_text = language
                .text("验证窗口已打开；完成后这里会自动更新")
                .to_string();
            let mut last_login_phase = String::new();
            for _ in 0..80 {
                // 6 秒一次：3 秒会触发服务端限流（error_code=7），确认握手会被丢掉
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(6))
                    .await;
                // 又发起了一轮登录：这张码已经作废，别再打网络，也别再写状态（#353）。
                let stale = this
                    .update(cx, |root, _| root.login_epoch != login_epoch)
                    .unwrap_or(true);
                if stale {
                    return;
                }
                let poll_settings = settings.clone();
                let poll_token = token.clone();
                let poll = cx.background_spawn(async move {
                    Session::new(poll_settings).check_qr_login(&poll_token)
                });
                let result = match poll.await {
                    Ok(result) => result,
                    Err(err) => {
                        // 单次失败（限流 / 网络抖动）不该结束整个登录流程，继续等下一轮
                        let _ = this.update(cx, |root, cx| {
                            if root.login_epoch != login_epoch {
                                return;
                            }
                            // 先记原文、先取文案：下面要对 root.login 取可变借用。
                            root.log_failure("登录轮询异常", &err);
                            let status_text = root.tr(RETRY_TEXT).to_string();
                            if let LoginState::Waiting {
                                status,
                                verify_window,
                                ..
                            } = &mut root.login
                            {
                                // 验证窗口打开失败的原因留着：一次网络抖动不该把它换掉。
                                if *verify_window != VerifyWindowState::Failed {
                                    *status = status_text;
                                }
                            }
                            cx.notify();
                        });
                        continue;
                    }
                };
                let status = if result.message.trim().is_empty() {
                    status_label(result.status, language).to_string()
                } else {
                    result.message.clone()
                };
                let cookie = result.cookie.trim().to_string();
                let finished = result.is_finished();
                let status_key = match result.status {
                    LoginStatus::Waiting => "waiting",
                    LoginStatus::Scanned => "scanned",
                    LoginStatus::Success => "success",
                    LoginStatus::Expired => "expired",
                    LoginStatus::Failed => "failed",
                };
                let phase = if result.need_second_verify {
                    "second_verify"
                } else if result.rate_limited {
                    "rate_limited"
                } else if verify_window == VerifyWindowState::Opened && !finished {
                    "second_verify_submitted"
                } else {
                    status_key
                };
                if last_login_phase != phase {
                    log_event(
                        LogLevel::Info,
                        LogTopic::App,
                        "login_poll",
                        &[
                            ("phase", phase),
                            ("status", status_key),
                            (
                                "rate_limited",
                                if result.rate_limited { "true" } else { "false" },
                            ),
                        ],
                    );
                    last_login_phase = phase.to_string();
                }
                if finished {
                    log_event(
                        LogLevel::Info,
                        LogTopic::App,
                        "login_success",
                        &[(
                            "second_verify",
                            if verify_window == VerifyWindowState::Opened {
                                "true"
                            } else {
                                "false"
                            },
                        )],
                    );
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != login_epoch {
                            return;
                        }
                        // 先同步写盘，写成功了才算登录：写盘失败时 Cookie 不进内存，
                        // 界面不会一边显示已登录、一边重启又掉线。这枚 Cookie 必须
                        // 当场落盘——用户可能登录成功三秒内就退出应用。
                        match root.settings.apply_login_cookie(&cookie) {
                            Ok(()) => {
                                // 会话只持会话输入那几个字段，换 Cookie 就是重建会话；其它设置
                                // （登录期间改过的主题、音量等）本来就没进过会话，不会被写回旧值。
                                match root.session.as_mut() {
                                    Some(session) => session.adopt(&root.settings),
                                    None => {
                                        root.session = Some(Session::new(&root.settings));
                                    }
                                }
                                // 新账号的 Cookie 已经生效：旧账号的曲目、历史、
                                // user_id 和在途装载全部收掉，新账号的歌只记在新账号头上。
                                root.reset_playback_for_new_identity();
                                // 扫码登录成功：解除登出记号，环境变量补全恢复（#192）。
                                root.env_cookie_opted_out = false;
                                // 换了一份登录凭据：旧账号的不可播结论与逐曲冷却
                                // 一并作废。账号 id / 会员状态的逐项比较在
                                // `refresh_account` 里，但账号信息读取失败时拿不到
                                // 新身份，这里先保守作废。
                                root.invalidate_identity_conclusions();
                                // 听歌模式同样按账号给：登录前留下的模式、探索卡和
                                // 失败终态不能带进新会话，在飞的请求也按序号丢掉。
                                root.reset_scene_state();
                                // 这个身份以前存过快照就先进内存，进页首帧直接显示（#394）。
                                root.preload_scene_modes(cx);
                                // 正停在听歌模式页就用新身份读一遍，否则页面要等
                                // 用户离开再回来才有内容。
                                if root.nav == Nav::Home {
                                    root.ensure_discover_loaded(cx);
                                }
                                if root.nav == Nav::Scenes {
                                    root.load_scenes(cx);
                                } else if root.nav == Nav::Library {
                                    root.load_playlists(cx);
                                }
                                // 新 Cookie 已生效，旧账号 id 不能再和它配对；范围缺失时按放行处理。
                                root.account = None;
                                if root.nav == Nav::Settings {
                                    root.refresh_upgrade_estimate(cx);
                                }
                                // 登录类挂起的恢复事件 = 重新登录成功（票 #112）。
                                log_prefetch_resume(root.prefetch_gate.note_login_success());
                                // 队列里可能还攒着登录前端改动拍的快照：拿现在这份盖掉它，
                                // 免得 300ms 后落盘时把别的字段写回登录前的值（#259）。
                                root.save_settings();
                                root.set_status_text(
                                    language.text("登录成功，正在读取账号信息…").to_string(),
                                );
                            }
                            Err(err) => {
                                let message =
                                    root.failure_text("登录成功但保存失败", &err, SAVE_TEXT);
                                root.notify_error_once("login-save-failed", message);
                            }
                        }
                        root.login = LoginState::Idle;
                        root.login_modal_open = false;
                        root.reset_modal_focus_state();
                        cx.notify();
                    });
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != login_epoch {
                            return;
                        }
                        root.refresh_account(cx);
                        root.load_liked_ids(cx);
                    });
                    return;
                }
                if result.rate_limited {
                    // 被限流就再多等一会儿，避免继续加压
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(9))
                        .await;
                }
                let expired = result.is_terminal_failure();
                // 二次验证窗口只拉起一次。打开失败后保留错误文案，等用户重开登录流程
                // （`start_login` 会重新建一份 NotRequested 的状态）。
                let step = verify_window_step(verify_window, result.need_second_verify);
                if step == VerifyWindowStep::Open {
                    // 这张码已经被新一轮登录顶掉就别再拉窗口：轮询在飞时重开登录，
                    // 旧码不该再有任何副作用（#353）。
                    let stale = this
                        .update(cx, |root, _| root.login_epoch != login_epoch)
                        .unwrap_or(true);
                    if stale {
                        return;
                    }
                    // 自动拉起验证窗口（libresoda 会经签名页桥接官方验证组件）；
                    // 用户在窗口里完成验证后，下一次轮询会拿到登录成功
                    let open_settings = settings.clone();
                    let open_token = token.clone();
                    let open = cx.background_spawn(async move {
                        Session::new(open_settings).open_second_verify(&open_token)
                    });
                    let (window_state, message) = match open.await {
                        Ok(_) => {
                            log_event(
                                LogLevel::Info,
                                LogTopic::App,
                                "login_second_verify_opened",
                                &[],
                            );
                            (
                                VerifyWindowState::Opened,
                                language
                                    .text("已打开二次验证窗口，请在其中完成验证")
                                    .to_string(),
                            )
                        }
                        Err(err) => {
                            // 这里没有 `root` 可借；脱敏由日志出口在写盘前统一做，
                            // 不依赖调用方是否拿得到 `root`。
                            let detail = err.to_string();
                            log_event(
                                LogLevel::Warn,
                                LogTopic::App,
                                "second_verify_open_failed",
                                &[("detail", detail.as_str())],
                            );
                            (
                                VerifyWindowState::Failed,
                                language
                                    .text("打开验证窗口失败，请改用官方客户端导出 Cookie。")
                                    .to_string(),
                            )
                        }
                    };
                    // 成功才置 Opened；失败置 Failed：下一轮不会再开窗，
                    // 也不会把错误文案换成「已打开」。
                    verify_window = window_state;
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != login_epoch {
                            return;
                        }
                        root.set_status_text(message.clone());
                        if let LoginState::Waiting {
                            status: slot,
                            need_second_verify: flag,
                            verify_window: state,
                            ..
                        } = &mut root.login
                        {
                            *flag = true;
                            *state = window_state;
                            *slot = message;
                        }
                        cx.notify();
                    });
                }
                let _ = this.update(cx, |root, cx| {
                    if root.login_epoch != login_epoch {
                        return;
                    }
                    if let LoginState::Waiting {
                        status: slot,
                        need_second_verify: flag,
                        verify_window: state,
                        ..
                    } = &mut root.login
                    {
                        apply_verify_window_result(
                            *state,
                            flag,
                            slot,
                            status,
                            result.need_second_verify,
                            &opened_text,
                        );
                    }
                    cx.notify();
                });
                if expired {
                    // 过期就自动换一张新码（会话只有 3 分钟，用户常常来不及扫/确认）。
                    // 只对开着的弹层生效：关着窗还一直建码，等于背着用户打网络（#353）。
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != login_epoch || !root.login_modal_visible() {
                            return;
                        }
                        // 新码刚到又判过期（服务端抖动/风控）就别一路换下去：
                        // 30 秒内连着换，说明不是用户没来得及扫（#353）。
                        let now = std::time::Instant::now();
                        let churning = root.login_refreshed_at.is_some_and(|at| {
                            now.saturating_duration_since(at) < Self::LOGIN_REFRESH_MIN_GAP
                        });
                        if churning {
                            log_event(
                                LogLevel::Warn,
                                LogTopic::App,
                                "login_qr_renew_blocked",
                                &[("reason", "churning")],
                            );
                            let message = language.text("二维码反复过期，请稍后重试").to_string();
                            root.login = LoginState::Failed(message.clone());
                            root.set_status_text(message);
                            cx.notify();
                            return;
                        }
                        let Some(renewals) = Self::take_renewal(root.login_renewals) else {
                            log_event(
                                LogLevel::Warn,
                                LogTopic::App,
                                "login_qr_renew_blocked",
                                &[("reason", "renewals")],
                            );
                            let message = language
                                .text("二维码多次过期，请重新获取二维码")
                                .to_string();
                            root.login = LoginState::Failed(message.clone());
                            root.set_status_text(message);
                            cx.notify();
                            return;
                        };
                        root.login_renewals = renewals;
                        // 只有真的往下建码才记这条：它是「过期分支走没走」的验收证据，
                        // 记在判断之前就等于把作废的码、关掉的弹层也算进来。
                        log_event(LogLevel::Warn, LogTopic::App, "login_qr_expired", &[]);
                        root.login_refreshed_at = Some(now);
                        root.set_status_text(
                            language.text("二维码已过期，正在自动换新码…").to_string(),
                        );
                        root.start_login(cx);
                    });
                    return;
                }
            }
            // 80 轮跑完还没有结果：落到失败态，别把弹层停在一屏不再刷新的旧内容上（#353）。
            // 弹层已经关掉就不写这条——用户看不见，写了只是脏数据。
            let _ = this.update(cx, |root, cx| {
                if root.login_epoch != login_epoch || !root.login_modal_visible() {
                    return;
                }
                let message = language
                    .text("二维码登录超时，请重新获取二维码")
                    .to_string();
                root.login = LoginState::Failed(message.clone());
                root.set_status_text(message);
                cx.notify();
            });
        })
        .detach();
    }

    /// 二维码倒计时的 1 秒重绘。
    ///
    /// 剩余时间是渲染那一刻按钟表现算的，而界面只在被 `cx.notify()` 之后才重画；
    /// 等待扫码这条路上唯一的周期重绘来自 6 秒一次的轮询，秒数于是 6 秒才跳一格（#353）。
    /// 这里补一个只重绘、不查网络的计时器：触发后放下标记，下一次渲染再挂上；
    /// 离开等待态或关掉弹层后没人再挂，它自己就停了。
    pub(crate) fn schedule_login_tick(&mut self, cx: &mut Context<Self>) {
        if self.login_tick_armed {
            return;
        }
        self.login_tick_armed = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            let _ = this.update(cx, |root, cx| {
                root.login_tick_armed = false;
                root.login_tick_probe.tick();
                root.login_tick_probe.app_entry();
                cx.notify();
            });
        })
        .detach();
    }

    /// 读取账号信息。音质配置不由账号状态推导，这里只刷新昵称、头像与 VIP。
    pub fn refresh_account(&mut self, cx: &mut Context<Self>) {
        if self.settings.cookie.trim().is_empty() {
            return;
        }
        // 发起时的登录身份：回来时若已经换过，这份账号信息属于旧身份，丢弃。
        let auth_epoch = self.auth_epoch;
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move { Session::new(settings).fetch_account() });
        cx.spawn(async move |this, cx| {
            let account = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.auth_epoch != auth_epoch {
                    return;
                }
                match account {
                    Ok(info) => {
                        let vip = info.vip;
                        if !info.avatar_url.trim().is_empty() {
                            root.ensure_covers(std::slice::from_ref(&info.avatar_url.clone()), cx);
                        }
                        // 不可播结论的作用域是「账号 × 会话」：账号 id 或会员状态
                        // 任一变化就整份作废，否则换号 / 刚续费的用户仍会被旧结论挡住。
                        let previous = root
                            .account
                            .as_ref()
                            .map(|account| (account.user_id.as_str(), account.vip));
                        let invalidated = root.unplayable.invalidate_if_account_changed(
                            previous,
                            (info.user_id.as_str(), info.vip),
                        );
                        if invalidated {
                            // 身份变了：旧账号的不可播结论与逐曲冷却一并作废；
                            // 在途预取带着旧身份起跑，代数推进后它们不能再写回
                            // 新集合或挂起管线。
                            root.invalidate_identity_conclusions();
                        }
                        root.account = Some(info.clone());
                        root.play_reporter.set_user_id(info.user_id.clone());
                        root.login = LoginState::LoggedIn(info.clone());
                        if root.nav == Nav::Settings {
                            root.refresh_upgrade_estimate(cx);
                        }
                        // 账号请求成功说明网络就绪；若收藏 ids 此前拉取失败，自动重试。
                        if root.liked_ids_failed {
                            root.load_liked_ids(cx);
                        }
                        let message = root.localized(
                            "已登录：{}（{}）",
                            &[
                                if info.nickname.is_empty() {
                                    root.tr("账号")
                                } else {
                                    info.nickname.as_str()
                                }
                                .to_string(),
                                if vip {
                                    root.tr("VIP")
                                } else {
                                    root.tr("非 VIP")
                                }
                                .to_string(),
                            ],
                        );
                        root.notify_success_once("login-ready", message);
                        // 音质配置不再随账号改写；其余设置由 `set_*` 各自即时落盘，
                        // 这里整体回填会把请求期间用户改动的字段覆盖回旧值。
                    }
                    Err(err) => {
                        let message = root.failure_text("读取账号信息失败", &err, REMOTE_TEXT);
                        root.notify_error_once("account-load-failed", message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 只应用主题、不保存：设置页与热重载共用这一套应用逻辑（#185）。
    ///
    /// 空/未识别的值回退到跟随系统；调用方自己决定要不要回写 `settings.theme`。
    pub(crate) fn apply_theme_state(&mut self, key: &str, cx: &mut Context<Self>) {
        match ThemeKind::from_key(key) {
            Some(theme) => {
                self.theme = theme;
                self.theme_follows_system = false;
            }
            None => {
                self.theme_follows_system = true;
                self.theme = theme::theme_from_appearance(cx.window_appearance());
            }
        }
        theme::set_theme(self.theme);
    }

    /// 设置界面主题并写入配置；一旦手动选择，不再跟随系统。
    pub fn set_ui_theme(&mut self, theme: ThemeKind, cx: &mut Context<Self>) {
        self.apply_theme_state(theme.key(), cx);
        self.settings.theme = theme.key().to_string();
        self.save_settings();
        // 文案要过词典：状态行现在真的会显示，英文界面不能露出中文。
        let label = if theme == ThemeKind::Light {
            self.tr("浅色")
        } else {
            self.tr("深色")
        };
        let status = self.localized("主题已切换为{}", &[label.to_string()]);
        self.set_status_text(status);
        cx.notify();
    }

    /// 主题恢复为跟随系统：清空配置里的 theme（空串 = auto），渲染时按窗口外观取值。
    pub fn set_ui_theme_system(&mut self, cx: &mut Context<Self>) {
        self.apply_theme_state("", cx);
        self.settings.theme = String::new();
        self.save_settings();
        self.set_status_text(self.tr("主题已恢复为跟随系统"));
        cx.notify();
    }

    /// 用系统默认应用打开配置文件。
    pub fn open_config_file(&mut self, cx: &mut Context<Self>) {
        apply_external_open(cx, config_open_target());
    }

    /// 用系统默认浏览器打开项目 GitHub 仓库。
    pub fn open_github_repository(&mut self, cx: &mut Context<Self>) {
        apply_external_open(cx, repository_open_target());
    }

    /// 打开歌词播放页，并按需加载当前（或正在装载）歌曲的歌词。
    pub fn open_lyrics(&mut self, cx: &mut Context<Self>) {
        if self.current_track().is_none() {
            self.set_status_text(self.tr("还没有正在播放的歌曲"));
            cx.notify();
            return;
        }
        if self.nav != Nav::Lyrics {
            self.lyrics_return_nav = Some(self.nav);
        }
        self.open_playback(cx);
    }

    /// 界面上该当成"当前曲"的那首：正在装载的优先（还没进队列也要显示），
    /// 其次才是队列当前曲。
    ///
    /// 播放页、歌词页、补原图都按这个口径取曲目；各写一遍的话，改一处漏一处，
    /// 用户就会看到封面和歌词对不上。
    pub(crate) fn current_track(&self) -> Option<TrackItem> {
        self.pending_track
            .clone()
            .or_else(|| self.queue.current().cloned())
    }

    /// 原图没有渲染期自动入队口子，调用方在切歌、进播放页、清缓存、点重试时显式要。
    ///
    /// 4 张在飞 / 32 张排队 / 切歌只留当前曲目，三条规则都由 `CoverStore` 管。
    pub(crate) fn ensure_original_cover(&mut self, url: &str, cx: &mut Context<Self>) {
        if self.cover_store.want_original(url) {
            self.pump_original_covers(cx);
        }
    }

    /// 驱动原图下载：保持最多 4 个在飞，完成一个补一个。
    pub(crate) fn pump_original_covers(&mut self, cx: &mut Context<Self>) {
        for url in self.cover_store.drain_original() {
            let settings = self.settings.clone();
            let work_url = url.clone();
            let fetch_url = url;
            let need_color = self.cover_store.color(&fetch_url).is_none();
            let work = cx.background_spawn(async move {
                let path = Session::new(settings).original_cover_path(&work_url);
                let color = path
                    .as_deref()
                    .filter(|_| need_color)
                    .and_then(sodam_core::color::dominant_color);
                (path, color)
            });
            cx.spawn(async move |this, cx| {
                let (path, color) = work.await;
                let _ = this.update(cx, |root, cx| {
                    // 和缩略图一样在回调里复核文件在不在：清缓存的清表也是
                    // 同一线程的 update，后清表会把这次抢先写进去的死路径一起扫掉。
                    // 重新下好的路径先清失败缓存（PR #348 二轮/三轮审查）。
                    if let Some(path) = path.as_ref() {
                        crate::ui::cover_cache::CoverImageCache::entity(cx)
                            .update(cx, |cache, cx| cache.invalidate_failed(path, cx));
                    }
                    let outcome = settle_original_cover(path, color, |file| file.exists());
                    let retryable =
                        matches!(outcome, CoverOutcome::Vanished | CoverOutcome::Failed);
                    root.cover_store.complete_original(&fetch_url, outcome);
                    // 原图下载成功但缩略图失败时，列表 / 队列也能立刻拿到封面。
                    if let Some(path) = root.cover_store.original_path(&fetch_url) {
                        root.cover_store.adopt_thumbnail(&fetch_url, path);
                    }
                    if retryable {
                        // 文件被清缓存 / 淘汰删掉，或下载失败：`complete_original`
                        // 已经记了一次尝试；两次到顶就不再重排。
                        // 清缓存进行中交给它的补偿；当前曲目在这里补一次，
                        // 歌词页不用等下一次切歌或手动点重试。
                        let displayed_cover =
                            current_cover_url(root.pending_track.as_ref(), root.queue.current());
                        if retry_current_original_cover(
                            root.cache_clearing,
                            displayed_cover.as_deref(),
                            &fetch_url,
                        ) {
                            root.ensure_original_cover(&fetch_url, cx);
                        }
                    }
                    // 一个下载完成就补下一个，始终有界并发。
                    root.pump_original_covers(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// 这首歌的歌词是否已就绪（拿到正常歌词/纯音乐终态，或请求还在路上）；空歌词/失败不算。
    fn lyrics_ready_for(&self, track_id: &str) -> bool {
        self.lyrics_track_id == track_id
            && (self.loading_lyrics
                || self.lyrics_kind == LyricsKind::Instrumental
                || !self.lyrics.is_empty())
    }

    pub(crate) fn lyrics_match_snapshot(&self, snapshot: &PlaybackSnapshot) -> bool {
        snapshot.track_id == self.lyrics_track_id
            && (self.pending_track.is_none() || self.pending_engine_load == Some(snapshot.load_seq))
    }

    fn reset_lyrics_follow(&mut self) {
        self.finish_middle_drag_for(DragTarget::Lyrics);
        self.cancel_lyrics_scroll_tween();
        self.pending_lyrics_scroll = None;
        self.lyrics_user_scroll_until = None;
        self.lyrics_position_anchor = None;
        self.lyrics_position_seconds = 0.0;
        self.lyrics_active = None;
        self.lyrics_seek_load = None;
        self.lyrics_scroll = gpui::ScrollHandle::new();
    }

    fn clear_lyrics(&mut self) {
        self.lyrics_request_seq = self.lyrics_request_seq.wrapping_add(1);
        self.reset_lyrics_follow();
        self.outgoing_lyrics = None;
        self.lyrics_fade_start = None;
        self.lyrics_opacity = 0.0;
        self.lyrics_track_id.clear();
        self.lyrics_title.clear();
        self.lyrics_artist.clear();
        self.lyrics_cover.clear();
        self.lyrics = Arc::default();
        self.lyrics_kind = LyricsKind::Empty;
        self.lyrics_error = None;
        self.loading_lyrics = false;
    }

    /// 新播放轮次与歌词请求去重无关。单曲循环也要解除上一轮的手动滚动暂停。
    fn start_track_lyrics(&mut self, track: &TrackItem, cx: &mut Context<Self>) {
        if self.lyrics_track_id == track.id {
            self.reset_lyrics_follow();
        }
        if self.nav == Nav::Lyrics {
            self.load_lyrics(track.clone(), false, cx);
        }
    }

    pub(crate) fn load_lyrics(&mut self, track: TrackItem, force: bool, cx: &mut Context<Self>) {
        if !force && self.lyrics_ready_for(&track.id) {
            return;
        }
        // 样张模式：歌词由样张提供，不让真实歌词覆盖（仅用于逐字高亮的视觉验证）。
        if self.lyrics_demo_position.is_some() {
            return;
        }
        if self.lyrics_track_id != track.id {
            // 连切时保留仍占主导的旧层，不能把刚开始淡入的中间曲重新画成不透明。
            let now = std::time::Instant::now();
            let old_opacity = self
                .outgoing_lyrics
                .as_ref()
                .map_or(0.0, |old| old.opacity_at(now));
            if self.lyrics_opacity > old_opacity && !self.lyrics.is_empty() && !cx.reduce_motion() {
                self.outgoing_lyrics = Some(super::OutgoingLyrics {
                    lines: self.lyrics.clone(),
                    position: self.lyrics_position_seconds,
                    offset: self.lyrics_scroll.offset().y,
                    opacity: self.lyrics_opacity,
                    started: now,
                });
            }
            self.reset_lyrics_follow();
        }
        self.lyrics_fade_start = None;
        self.lyrics_opacity = 0.0;
        self.lyrics_request_seq = self.lyrics_request_seq.wrapping_add(1);
        let request_seq = self.lyrics_request_seq;
        self.loading_lyrics = true;
        self.lyrics = Arc::new(Vec::new());
        self.lyrics_kind = LyricsKind::Empty;
        self.lyrics_active = None;
        self.lyrics_error = None;
        self.lyrics_title = track.title.clone();
        self.lyrics_artist = track.artist.clone();
        self.lyrics_cover = track.cover.clone();
        self.lyrics_track_id = track.id.clone();
        // 切歌了：排队里的原图多半是已经划过去的歌，只留当前曲目的封面；
        // 被剔掉的退回可重排，那些歌下次播放时会自然重新请求。
        self.cover_store.retain_original_only(&track.cover);
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        self.ensure_original_cover(&track.cover, cx);
        // 播放页延迟显示加载提示，不再同时弹出瞬时的全局提示。
        cx.notify();

        let settings = self.settings.clone();
        let work_track = track.clone();
        let work = cx.background_spawn(async move { Session::new(settings).lyrics(&work_track) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.lyrics_request_seq != request_seq {
                    return;
                }
                root.loading_lyrics = false;
                root.lyrics_fade_start = None;
                match result {
                    Ok(outcome) => {
                        let kind = outcome.kind;
                        root.lyrics_kind = kind;
                        root.lyrics = Arc::new(match kind {
                            LyricsKind::Lines => outcome.lines,
                            LyricsKind::Instrumental | LyricsKind::Empty => Vec::new(),
                        });
                        root.lyrics_active = None;
                        // 由 render 用当前进度选中并排版新句，再根据实测行高定位。
                        let message = root
                            .localized(lyrics_status_key(kind), std::slice::from_ref(&track.title));
                        root.set_status_text(message);
                    }
                    Err(err) => {
                        root.lyrics = Arc::new(Vec::new());
                        root.lyrics_kind = LyricsKind::Empty;
                        root.lyrics_active = None;
                        root.log_failure("读取歌词失败", &err);
                        root.lyrics_error = Some(root.tr(REMOTE_TEXT).to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 把推荐流 / 听歌模式的曲目装进队列；`autoplay` 为假时停在待播状态。
    ///
    /// `take_over` 为 `Keep` 表示这轮装载不是用户此刻在用的东西：整份结果丢掉，
    /// 队列、页面、歌词一样都不动——他已经自己找了别的在听，再塞进来就是抢。
    pub(crate) fn activate_recommended_queue(
        &mut self,
        source: RecommendationSource,
        tracks: Vec<TrackItem>,
        label: &str,
        autoplay: bool,
        ticket: LoadTicket,
        cx: &mut Context<Self>,
    ) {
        let origin = match source.scene.as_ref() {
            Some(scene) => QueueOrigin::FeedMode(scene.sub_queue_type.clone()),
            None => QueueOrigin::Feed,
        };
        // 队列已经就位，自己留下的切换态必须在这里终结。
        //
        // `switching_queue` 会让歌词页整页停在「正在切换」的加载态
        // （`lyrics_view` 开头的守卫）。原先只有推荐流在**加载回调**里清它，
        // 而听歌模式走的是 `start_scene_queue` → 本函数，回调里忘了清，
        // 于是点进「熟悉模式 / 新鲜模式」后歌词页永久转圈，但音频其实已经在放。
        //
        // 认领不到就整份丢掉：这轮已经被顶掉，队列、页面、歌词一样都不动。
        if !self.clear_own_queue_switch(ticket.switch_seq) {
            return;
        }
        if matches!(ticket.take_over, ViewTakeover::Keep) {
            // 用户已经自己走了：这份结果不属于他此刻在用的任何东西，整份丢掉。
            return;
        }
        self.queue.replace(tracks, 0);
        self.played_history.clear();
        self.playback_error = None;
        self.new_playback_round();
        self.queue_origin = origin;
        self.carousel.detached_feed = false;
        self.carousel.fresh_is_queue = false;
        // 推荐流固定列表循环：模式按钮在那边不显示，不能沿用歌单里的单曲循环。
        self.queue.mode = sodam_core::queue::PlayMode::ListLoop;
        self.queue.reset_shuffle_round();
        self.recommendation = Some(source);
        self.sync_queue_cache();
        let covers: Vec<String> = self
            .queue
            .tracks()
            .iter()
            .map(|track| track.cover.clone())
            .collect();
        self.ensure_covers(&covers, cx);
        if self.queue_origin == QueueOrigin::Feed {
            self.finish_middle_drag_for(DragTarget::Discover);
            self.discover_list.reset(self.queue.len() + 2);
            self.set_nav(Nav::Home, cx);
        } else {
            self.open_lyrics(cx);
        }
        // 切页会清空状态行，确认消息要在切页之后写。
        self.set_status("已切换到{}队列", &[label.to_string()]);
        if autoplay {
            self.start_track(true, cx);
        } else {
            self.pause_pending(cx);
        }
        self.prepare_carousel(cx);
    }

    pub(crate) fn sync_scenes_list(&mut self) {
        if !matches!(self.scene_filter, crate::views::scenes::Filter::All)
            && crate::views::scenes::visible_modes(self).next().is_none()
        {
            self.scene_filter = crate::views::scenes::Filter::All;
        }
        let width = self.scenes_width.lock().map(|width| *width).unwrap_or(0.0);
        // 官方 SceneMode.vue 的自适应公式：floor((width - 48) / 187)。
        let columns = if width <= 48.0 {
            4
        } else {
            ((width - 48.0) / 187.0).floor().clamp(1.0, 8.0) as usize
        };
        let old_columns = (self.scenes_common_columns, self.scenes_card_columns);
        self.scenes_common_columns = if width <= 48.0 {
            4
        } else {
            ((width + theme::space::MD) / 175.0).floor().clamp(2.0, 4.0) as usize
        };
        self.scenes_card_columns = columns;
        let common_rows = crate::views::scenes::visible_modes(self)
            .count()
            .div_ceil(self.scenes_common_columns);
        let card_rows = self.scene_cards.len().div_ceil(columns).max(1);
        let count =
            common_rows + card_rows + 3 + usize::from(crate::views::scenes::can_expand(self));
        let columns_changed = old_columns != (self.scenes_common_columns, self.scenes_card_columns);
        if columns_changed || count < self.scenes_list_items {
            self.finish_middle_drag_for(DragTarget::Scenes);
            self.scenes_list.reset(count);
        } else if count > self.scenes_list_items {
            let old = self.scenes_list_items;
            self.scenes_list.splice(old..old, count - old);
        }
        self.scenes_list_items = count;
    }

    pub fn load_scenes(&mut self, cx: &mut Context<Self>) {
        // 只拦自己那条探索卡请求：模式在重试时点「加载更多」，照常补卡。
        if self.loading_scene_cards {
            self.set_status_text(self.tr("正在加载…"));
            cx.notify();
            return;
        }
        let existing_ids: Vec<u64> = self
            .scene_cards
            .iter()
            .filter_map(|card| card.inner_block_id.parse().ok())
            .collect();
        // 模式和探索卡是两次请求：模式读不读只看它自己手上有没有、过没过期，
        // 不能拿「探索卡有没有数据」当判据（#213 / #394）。
        let needs_modes = self.scene_modes_needs_request();
        self.loading_scene_cards = true;
        if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
            let existing = existing_ids.len().to_string();
            let modes = if needs_modes { "true" } else { "false" };
            log_event(
                LogLevel::Debug,
                LogTopic::App,
                "scenes_load_start",
                &[("existing", existing.as_str()), ("modes", modes)],
            );
        }
        // 页面上已经有整份模式时，后台换新不用状态行报「正在读取」：
        // 页面本来就是满的，换新失败会另给提示。
        let message = if needs_modes && self.scenes.is_empty() {
            self.tr("正在读取听歌模式…").to_string()
        } else if existing_ids.is_empty() {
            self.tr("正在读取探索歌单…").to_string()
        } else {
            self.tr("正在加载更多探索歌单…").to_string()
        };
        self.set_status_text(message);
        cx.notify();
        // 两条请求各跑各的：模式慢或失败都不用等探索卡（#213）。
        if needs_modes {
            self.start_scene_modes_request(false, cx);
        } else if self.scenes.is_empty() && self.scene_modes_preload_pending {
            // 缓存还在读：先把两格本地模式亮出来，读完再决定要不要出网。
            self.show_scene_modes_seed();
        }
        self.start_scene_cards_request(existing_ids, cx);
    }

    /// 发一次模式请求；页面上已经有快照时，这就是一次后台换新。
    ///
    /// 这里不再读盘：快照在启动 / 登录后就已经进了内存（见 [`Self::preload_scene_modes`]），
    /// 进页首帧直接显示，请求只负责换新（#394）。
    fn start_scene_modes_request(&mut self, retry: bool, cx: &mut Context<Self>) {
        self.scene_modes_state = SceneModesState::Loading;
        self.scene_modes_refresh_failed = false;
        self.scene_modes_seq = self.scene_modes_seq.wrapping_add(1);
        let request_seq = self.scene_modes_seq;
        // 手上什么都没有：先把「熟悉 / 新鲜」亮出来，请求再慢也不挡首屏。
        if self.scenes.is_empty() {
            self.show_scene_modes_seed();
        }
        self.spawn_scene_modes_request(request_seq, retry, cx);
    }

    /// 进页要不要出网换新：有内容就看新鲜度，换新失败过就等用户点重试。
    fn scene_modes_needs_request(&self) -> bool {
        if self.scene_modes_preload_pending {
            // 快照还在读盘时一律不出网：手上是空的不代表没有缓存，
            // 拿「还没读到」当「没有」会白打一轮签名请求。
            return false;
        }
        should_refresh_scene_modes(
            self.scene_modes_state,
            self.scene_modes_refresh_failed,
            self.scene_modes_obtained_at,
            SystemTime::now(),
        )
    }

    /// 清空缓存之后：盘上那份没了，人正停在这一页就按当前状态重判一次要不要出网。
    ///
    /// 被作废的那次读盘本来负责「读完再定」，刚被收掉的重试按钮也不会自己再出现：
    /// 没人接手的话页面会停在两格种子上，等用户离开这一页再回来才动。
    fn resume_scene_modes_after_cache_clear(&mut self, cx: &mut Context<Self>) {
        if self.nav == Nav::Scenes && self.scene_modes_needs_request() {
            self.start_scene_modes_request(false, cx);
        }
    }

    /// 启动 / 登录后把当前身份的快照读进内存（#394）。
    ///
    /// 进页直接用这份：读盘慢、断网、签名服务挂都影响不到顶部那排模式。
    /// 读盘在后台；回来时身份换了就丢掉，已经拿到这次的服务端结果也不覆盖。
    pub(crate) fn preload_scene_modes(&mut self, cx: &mut Context<Self>) {
        let Some(login_key) = self.scene_modes_login_key() else {
            return;
        };
        self.scene_modes_preload_seq = self.scene_modes_preload_seq.wrapping_add(1);
        let preload_seq = self.scene_modes_preload_seq;
        self.scene_modes_preload_pending = true;
        let read = cx.background_spawn({
            let login_key = login_key.clone();
            async move { sodam_core::scene_cache::load_scene_modes(&login_key) }
        });
        cx.spawn(async move |this, cx| {
            let snapshot = read.await;
            let _ = this.update(cx, |root, cx| {
                // 排队之后又排过一次读盘（登出 / 换号 / 清过缓存）：这份已经作废，
                // 新那次的 pending 和内容都由它自己管，这里别动。
                if root.scene_modes_preload_seq != preload_seq
                    || root.scene_modes_login_key().as_deref() != Some(login_key.as_str())
                {
                    return;
                }
                root.scene_modes_preload_pending = false;
                // 这次已经拿到服务端结果：比盘上的新，别用旧快照盖回去。
                let snapshot = match root.scene_modes_origin {
                    SceneModesOrigin::Server => None,
                    _ => snapshot,
                };
                if let Some(snapshot) = snapshot {
                    if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
                        let modes = snapshot.scenes.len().to_string();
                        log_event(
                            LogLevel::Debug,
                            LogTopic::App,
                            "scenes_modes_snapshot",
                            &[("modes", modes.as_str())],
                        );
                    }
                    root.install_scene_modes(
                        snapshot.scenes,
                        SceneModesOrigin::Snapshot,
                        Some(snapshot.saved_at),
                    );
                    // 请求先失败、快照后到：内容补上了，但「这次没换成」要留着，
                    // 页头据此给一颗重试。
                    if root.scene_modes_state == SceneModesState::Failed {
                        root.scene_modes_state = SceneModesState::Ready;
                        root.scene_modes_refresh_failed = true;
                    }
                }
                // 人正停在这一页：缓存读完了，现在才决定要不要出网换新。
                if matches!(root.nav, Nav::Scenes | Nav::Home) && root.scene_modes_needs_request() {
                    root.start_scene_modes_request(false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 真正出网的那一条：结果回来按序号认领，再交给 `apply_scene_modes`。
    fn spawn_scene_modes_request(&mut self, request_seq: u64, retry: bool, cx: &mut Context<Self>) {
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::scene_modes(&Session::new(settings))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                // 登出 / 换号后旧请求才回来：结果属于上一个身份，丢掉。
                if root.scene_modes_seq != request_seq {
                    return;
                }
                root.apply_scene_modes(result, retry, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 快照的键：当前 Cookie；未登录时没有键。
    ///
    /// 不用账号 id，它要等 `/luna/pc/me` 回来，离线时正好拿不到。
    fn scene_modes_login_key(&self) -> Option<String> {
        let cookie = self.settings.cookie.trim();
        if cookie.is_empty() {
            None
        } else {
            Some(cookie.to_string())
        }
    }

    /// 把一份列表换上页面：行数、内容来源和「拿到时刻」一起更新。
    ///
    /// 这里不预取封面：模式格子画的是按 `sub_queue_type` 找的本地图标，
    /// 封面落盘前也清掉了，页面和盘上都不留。
    /// 启动预加载也走这里，别让它在开窗时拉一串图（#394）。
    fn install_scene_modes(
        &mut self,
        modes: Vec<SceneItem>,
        origin: SceneModesOrigin,
        saved_at: Option<SystemTime>,
    ) {
        if modes.is_empty() {
            return;
        }
        self.scenes = Arc::new(modes);
        self.scene_modes_origin = origin;
        self.scene_modes_obtained_at = saved_at;
        self.sync_scenes_list();
    }

    /// 先把本地那两格亮出来：它们本来就不依赖接口，没理由陪请求一起等。
    fn show_scene_modes_seed(&mut self) {
        self.install_scene_modes(
            sodam_core::library::scene_modes_seed(),
            SceneModesOrigin::Seed,
            None,
        );
    }

    /// 成功拿到整份列表后落一份快照，写盘在后台，失败只记日志。
    fn save_scene_modes_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(login_key) = self.scene_modes_login_key() else {
            return;
        };
        // 排队那一刻的清理代数：期间登出或清过缓存，这次写就作废（scene_cache 内比）。
        let ticket = sodam_core::scene_cache::ticket(&login_key);
        let scenes = self.scenes.clone();
        cx.background_spawn(async move {
            if let Err(err) =
                sodam_core::scene_cache::save_scene_modes(&login_key, scenes.as_slice(), ticket)
            {
                let error = err.to_string();
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "scenes_modes_cache_write_failed",
                    &[("error", error.as_str())],
                );
            }
        })
        .detach();
    }

    /// 模式结果落回：成功换列表并落快照；失败时手上能点的内容留着并提示；
    /// 服务端没给可用模式时内容也留着，但只在用户手点重试时给一句，自动刷新不吭声。
    fn apply_scene_modes(
        &mut self,
        result: anyhow::Result<Vec<SceneItem>>,
        retry: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            // 服务端这次一条可用的模式都没给：不是网络失败，也不是换新成功。
            // 列表、来源、新鲜度都不动——手上那份过期或没有时，下一次进页会再试。
            // 页面不弹「检查网络」，状态也不记成 `Failed`（那会连探索卡的自动加载
            // 一起挡住）。这不是异常，Info 记一笔就够：新账号本来就没有服务端模式。
            Ok(modes) if !has_server_modes(&modes) => {
                log_event(
                    LogLevel::Info,
                    LogTopic::App,
                    "scenes_modes_empty_answer",
                    &[],
                );
                self.scene_modes_state = SceneModesState::Ready;
                if retry {
                    self.set_status_text(self.tr("服务端暂时没有可用的模式"));
                }
            }
            Ok(modes) => {
                self.scene_modes_state = SceneModesState::Ready;
                self.scene_modes_refresh_failed = false;
                if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
                    let count = modes.len().to_string();
                    log_event(
                        LogLevel::Debug,
                        LogTopic::App,
                        "scenes_modes_applied",
                        &[("modes", count.as_str())],
                    );
                }
                // 这次拿到的时刻就是新的新鲜度起点：6 小时内进页都不再出网。
                self.install_scene_modes(modes, SceneModesOrigin::Server, Some(SystemTime::now()));
                // 盘上记下这次结果：一条可用的服务端模式都没有就不写，旧快照留着。
                self.save_scene_modes_snapshot(cx);
                if retry {
                    self.set_status_text(self.tr("常用模式已更新"));
                }
            }
            Err(err) => {
                // 发请求前一定装过种子或快照，页面上总有能点的内容：留着并提示。
                // 「这次没换成」也记下来，页头据此给一颗重试（#394）。
                let error = err.to_string();
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "scenes_modes_failed",
                    &[("error", error.as_str())],
                );
                let message = self.failure_text("读取听歌模式失败", &err, REMOTE_TEXT);
                self.notify_warning_once("scenes-load-failed", message);
                self.scene_modes_refresh_failed = true;
                self.scene_modes_state = state_after_failed_refresh(self.scene_modes_origin);
            }
        }
    }

    /// 发一次探索卡请求：结果只动探索卡，不碰模式状态。
    fn start_scene_cards_request(&mut self, existing_ids: Vec<u64>, cx: &mut Context<Self>) {
        self.scene_cards_seq = self.scene_cards_seq.wrapping_add(1);
        let request_seq = self.scene_cards_seq;
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            let result = if existing_ids.is_empty() {
                sodam_core::library::scene_discover_cards(&session).and_then(|mut cards| {
                    if cards.is_empty() {
                        cards = sodam_core::library::scene_discover_cards_more(
                            &session,
                            &existing_ids,
                        )?;
                    }
                    Ok(cards)
                })
            } else {
                sodam_core::library::scene_discover_cards_more(&session, &[])
            };
            let mut cards = result?;
            cards.retain(|card| {
                card.inner_block_id
                    .parse::<u64>()
                    .map(|id| !existing_ids.contains(&id))
                    .unwrap_or(true)
            });
            Ok::<_, anyhow::Error>(cards)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.scene_cards_seq != request_seq {
                    return;
                }
                root.loading_scene_cards = false;
                match result {
                    Ok(cards) => {
                        root.scene_cards_failed = false;
                        if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
                            let count = cards.len().to_string();
                            log_event(
                                LogLevel::Debug,
                                LogTopic::App,
                                "scenes_cards_applied",
                                &[("cards", count.as_str())],
                            );
                        }
                        let covers: Vec<String> = cards
                            .iter()
                            .map(|card| card.playlist.cover.clone())
                            .collect();
                        let added = cards.len();
                        let mut all_cards = root.scene_cards.as_ref().clone();
                        all_cards.extend(cards);
                        root.scene_cards = Arc::new(all_cards);
                        root.sync_scenes_list();
                        if root.nav == Nav::Scenes {
                            root.ensure_covers(&covers, cx);
                        }
                        root.prepare_extra_slides(cx);
                        if root.nav == Nav::Scenes && added == 0 {
                            root.set_status_text(root.tr("没有更多探索歌单"));
                        } else if root.nav == Nav::Scenes {
                            let message =
                                root.localized("探索歌单已追加 {} 张", &[added.to_string()]);
                            root.set_status_text(message);
                        }
                    }
                    Err(err) => {
                        root.scene_cards_failed = true;
                        let error = err.to_string();
                        log_event(
                            LogLevel::Warn,
                            LogTopic::App,
                            "scenes_cards_failed",
                            &[("error", error.as_str())],
                        );
                        if root.nav == Nav::Scenes {
                            let message = root.failure_text("读取探索歌单失败", &err, REMOTE_TEXT);
                            root.notify_warning_once("scenes-load-failed", message);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 只重发「常用模式」：不追加探索卡，也不写「没有更多探索歌单」。
    ///
    /// 页面上的重试按钮走这条：模式单独失败时，探索卡那边可能已经有数据了，
    /// 再跑一遍 `load_scenes` 只会顺手读卡，和用户按的那颗按钮对不上（#213）。
    pub fn retry_scene_modes(&mut self, cx: &mut Context<Self>) {
        if matches!(self.scene_modes_state, SceneModesState::Loading) {
            // 模式请求还在飞：给一句反馈，别让按钮看起来没接上。
            self.set_status_text(self.tr("正在加载…"));
            cx.notify();
            return;
        }
        self.set_status_text(self.tr("正在读取听歌模式…"));
        cx.notify();
        self.start_scene_modes_request(true, cx);
    }

    pub fn start_scene_queue(&mut self, scene: SceneItem, cx: &mut Context<Self>) {
        self.record_mode_click(&scene.sub_queue_type);
        let origin = QueueOrigin::FeedMode(scene.sub_queue_type.clone());
        if self.queue_origin == origin {
            self.open_playback(cx);
            return;
        }
        let scene_name = self.scene_display_text(&scene.sub_queue_type, &scene.text);
        let switch_seq = self.begin_queue_switch(origin, &scene_name, cx);
        let load_nav_seq = self.nav_seq;
        self.loading_recommendation = true;
        // 在飞的推荐装载到此作废：它回来时 `loading_recommendation` 已经由这次
        // 听歌模式接管，不能让旧回调把加载态清掉——清了之后心跳就会去起翻页，
        // 把 `recommendation_request_seq` 推走，本次结果回来直接判过期。
        self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        let request_seq = self.recommendation_request_seq;
        self.set_status_text(self.localized("正在加载「{}」队列…", &[scene_name]));
        cx.notify();

        let settings = self.settings.clone();
        let played_media = self.play_reporter.played_media();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_scene_start(
                &Session::new(settings),
                scene,
                &played_media,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.recommendation_request_seq != request_seq {
                    // 有更新的请求接过去了：队列和页面都别动，但自己那次切换态还得
                    // 收——没人收得走它，歌词页会一直停在「正在加载…」。
                    root.clear_own_queue_switch(switch_seq);
                    return;
                }
                root.loading_recommendation = false;
                match result {
                    Ok(start) => {
                        // 听歌模式和电台是用户点卡片显式进来的，路径上不补这一层；
                        // 这次只收回推荐流那条自动装载。
                        root.activate_recommended_queue(
                            start.source,
                            start.tracks,
                            root.tr("听歌模式"),
                            true,
                            LoadTicket {
                                take_over: ViewTakeover::Take,
                                switch_seq,
                            },
                            cx,
                        );
                    }
                    Err(err) => {
                        // 失败也要结束切换态：否则歌词页会停在「正在切换」的
                        // 加载态上，用户既看不到错误也回不去。
                        //
                        // 并且和推荐流保持一致——回到有重试入口的页面（听歌模式列表），
                        // 而不是留在已经停播的歌词页上。
                        //
                        // 只在还认领得到、而且人还停在这一页时才跳：票被推走说明他
                        // 自己换了队，`nav_seq` 变了说明他翻去了别处，都不该把他拽回来。
                        if root.clear_own_queue_switch(switch_seq) {
                            if root.nav_seq == load_nav_seq {
                                root.set_nav(Nav::Scenes, cx);
                            }
                            let message =
                                root.failure_text("加载听歌模式队列失败", &err, REMOTE_TEXT);
                            root.notify_error_once("scene-queue-load-failed", message);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 装载第一首但不播放，停在第一秒等待用户点播放。
    ///
    /// 第一首正好放不出来时不停在这首上：照播放路径的做法换到下一首能播的
    /// （票 #109），换过去之后仍然只装载，不替用户按下播放。
    pub(crate) fn pause_pending(&mut self, cx: &mut Context<Self>) {
        self.playing = true;
        self.play_seq = self.play_seq.wrapping_add(1);
        let request_seq = self.play_seq;
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        self.start_track_lyrics(&track, cx);
        self.pending_track = Some(track.clone());
        self.pending_engine_load = None;
        self.pending_preload = Some((request_seq, false));
        self.progress_preview = Some(0.0);
        self.wake_heartbeat();
        self.set_status("已准备播放：{}", std::slice::from_ref(&track.title));
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        cx.notify();
        let settings = self.settings.clone();
        let account_is_vip = self.account.as_ref().map(|a| a.vip);
        // 这次装载属于哪一份登录身份：回来时若已经换过，结论不成立。
        let auth_epoch = self.auth_epoch;
        // 这次装载用的是哪台签名服务（四审 diff 外 Major）：旧服务回来的失败
        // 不能挂预取、不能替用户换歌、也不该把签名错误留在界面上。
        let request_signer = (settings.signer_url.clone(), settings.signer_token.clone());
        let work_track = track.clone();
        let work = cx.background_spawn(async move {
            Session::new(settings).download_to_cache(&work_track, account_is_vip)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.play_seq != request_seq {
                    return;
                }
                let play_requested = root.pending_preload.take() == Some((request_seq, true));
                root.pending_track = None;
                root.playing = false;
                root.drop_progress_preview();
                // 这次尝试横跨了一次登录 / 换账号：旧账号的结论不能拿来记不可播、
                // 挂预取、落闸或替用户换歌，提示也一起丢掉，新一轮会重写（#108 的做法）。
                // 装载没成功，引擎里还是原来那首，`playing` 交还给引擎快照。
                if root.auth_epoch != auth_epoch {
                    root.playing = root.engine.snapshot().playing;
                    return;
                }
                if play_requested {
                    // 预载已经结束，走正常播放入口复用缓存，不在下载中重复发请求。
                    root.start_track(true, cx);
                    return;
                }
                if result.is_ok() {
                    // 第一首准备好也算一次成功的装载：作废旧一轮「扫一圈」的游标。
                    // 只在成功时做，与 `start_track` 成功分支的位置一致。
                    root.new_playback_round();
                }
                if let Err(err) = result {
                    let context = load_failure_context(err.stage, root.language);
                    root.log_failure(&context, &err);
                    // 旧签名服务出发的失败（四审 diff 外 Major）：用户已经换走，
                    // 不挂预取、不记不可播、不替用户跳歌，提示交给切换流程。
                    if root.settings.signer_url != request_signer.0
                        || root.settings.signer_token != request_signer.1
                    {
                        return;
                    }
                    // 全局故障同样挂起预取：这条路先看见了故障，预取没理由继续重打。
                    root.suspend_prefetch(&err);
                    // 换不换歌只看失败的结论是关于这一首还是关于整个账号 / 环境，
                    // 与 `start_track` 同一个判据（票 #109）。换过去之后仍然只装载，
                    // 不替用户按下播放。
                    if err.is_per_track() {
                        root.unplayable.record_failure(&track.id, &err);
                        // 有没有真的换过去，以队列推进的返回值为准：它内部本来就是
                        // 同一个查找，先问一遍再问一遍只会得到两个答案。
                        let advanced = {
                            let unplayable = &root.unplayable;
                            root.queue
                                .advance_playable(|id| unplayable.is_unavailable(id))
                                .is_some()
                        };
                        if advanced {
                            let message = root.tr(play_failure_text(&err, true)).to_string();
                            // 换到了：这条轻提示属于一次性反馈，与这次结论无关的
                            // 旧错误提示同时撤下。
                            root.playback_error = None;
                            root.clear_round_exhaustion();
                            root.notify_warning_once("track-unavailable", message);
                            root.sync_queue_cache();
                            root.pause_pending(cx);
                        } else {
                            // 扫一圈都确认放不出来：和播放路径同一句落闸结论。
                            root.halt_exhausted_round();
                        }
                    } else {
                        // 全局故障与网络抖动：不换歌，把该做的动作留在错误提示里。
                        // 这条路没播过声音，不能说「已跳过」，也不能说「已停止播放」。
                        root.playback_error = Some(root.tr(pending_failure_text(&err)).to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开播放页；永远不改变当前队列来源。
    pub fn open_playback(&mut self, cx: &mut Context<Self>) {
        if self.nav == Nav::Lyrics {
            self.ensure_playback_assets(cx);
        } else {
            self.set_nav(Nav::Lyrics, cx);
        }
        if self.lyrics_return_nav.is_none() {
            self.lyrics_return_nav = Some(Nav::Home);
        }
        cx.notify();
    }

    /// 打开发现页：只切换页面并加载独立推荐缓存，不打断当前播放或替换队列。
    pub fn activate_recommendation(&mut self, cx: &mut Context<Self>) {
        // 当前来源可能仍是上一个歌单。只要有换队在途，就让它的回调失效。
        if self.switching_queue.is_some() {
            self.abandon_queue_switch();
        }
        self.set_nav(Nav::Home, cx);
        self.ensure_discover_loaded(cx);
        if self.scene_modes_needs_request() {
            self.start_scene_modes_request(false, cx);
        }
    }

    fn ensure_discover_loaded(&mut self, cx: &mut Context<Self>) {
        self.prepare_carousel(cx);
        // 仅复用当前登录身份启动的推荐队列，热换号保留的旧队列只用于播放。
        if self.live_discover_feed() || self.initial_feed_failed() {
            return;
        }
        if self.switching_queue.is_some() || self.loading_discover {
            return;
        }
        if self.discover_tracks.is_empty() && self.discover_error.is_none() {
            self.load_discover(cx);
        }
    }

    /// 发现页独立推荐缓存首次装载；只写 discover_*，不碰播放队列和引擎。
    fn load_discover(&mut self, cx: &mut Context<Self>) {
        if self.loading_discover || self.settings.cookie.trim().is_empty() {
            return;
        }
        self.loading_discover = true;
        self.discover_error = None;
        self.discover_request_seq = self.discover_request_seq.wrapping_add(1);
        let request_seq = self.discover_request_seq;
        let settings = self.settings.clone();
        let played_media = self.play_reporter.played_media();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_start(&Session::new(settings), &played_media)
        });
        cx.spawn(async move |this, cx| {
            let mut work = work;
            let result = first_of(
                &mut work,
                cx.background_executor().timer(RECOMMENDATION_DEADLINE),
            )
            .await;
            if result.is_none() {
                work.detach();
            }
            let _ = this.update(cx, |root, cx| {
                if root.discover_request_seq != request_seq {
                    return;
                }
                root.loading_discover = false;
                match result {
                    Some(Ok(start)) => {
                        root.discover_tracks = Arc::new(start.tracks);
                        root.discover_source = Some(start.source);
                        root.discover_error = None;
                        root.prepare_carousel(cx);
                    }
                    Some(Err(err)) => {
                        let message = root.failure_text("加载推荐队列失败", &err, REMOTE_TEXT);
                        root.discover_error = Some(message);
                    }
                    None => {
                        let message = root.tr(REMOTE_TEXT).to_string();
                        root.discover_error = Some(message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 发现页独立推荐缓存的「加载更多」；当前播放队列保持不变。
    pub(crate) fn load_more_discover(&mut self, manual: bool, cx: &mut Context<Self>) {
        let Some(source) = self.discover_source.clone() else {
            return;
        };
        if !source.has_more
            || self.loading_discover
            || self.loading_more_discover
            || self.settings.cookie.trim().is_empty()
        {
            return;
        }
        self.loading_more_discover = true;
        self.discover_page_feed_seq = None;
        self.discover_request_seq = self.discover_request_seq.wrapping_add(1);
        let request_seq = self.discover_request_seq;
        if manual {
            self.set_status_text(self.tr("正在加载更多推荐…"));
        }
        cx.notify();
        let settings = self.settings.clone();
        let played_media = self.play_reporter.played_media();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_append(&Session::new(settings), &source, &played_media)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.discover_request_seq != request_seq {
                    return;
                }
                root.finish_discover_page(result, cx);
            });
        })
        .detach();
    }

    fn finish_discover_page(
        &mut self,
        result: anyhow::Result<sodam_core::library::RecommendedBatch>,
        cx: &mut Context<Self>,
    ) {
        self.loading_more_discover = false;
        let promoted = self.discover_page_feed_seq.take() == Some(self.recommendation_request_seq)
            && self.live_discover_feed();
        if promoted {
            self.loading_recommendation = false;
        }
        match result {
            Ok(batch) => {
                // 预览仍要保留这页。若已点播，则把同一批结果追加到现有队列，保留用户的队列编辑。
                let tracks = Arc::make_mut(&mut self.discover_tracks);
                let before = tracks.len();
                let mut added = sodam_core::queue::append_unique_tracks(tracks, batch.tracks);
                self.discover_source = Some(batch.source);
                let new_tracks = &tracks[before..];
                let covers: Vec<_> = new_tracks.iter().map(|track| track.cover.clone()).collect();
                if promoted {
                    added = self.queue.append(new_tracks.to_vec());
                    self.recommendation = self.discover_source.clone();
                    self.sync_queue_cache();
                }
                self.ensure_covers(&covers, cx);
                self.set_status("已加载 {} 首推荐", &[added.to_string()]);
            }
            Err(err) => {
                let message = self.failure_text("加载更多推荐失败", &err, REMOTE_TEXT);
                self.notify_warning_once("recommendation-more-failed", message);
            }
        }
        cx.notify();
    }

    pub(crate) fn retry_recommendation_or_discover(&mut self, cx: &mut Context<Self>) {
        if self.live_discover_feed() || self.initial_feed_failed() {
            self.retry_recommendation(cx);
            return;
        }
        if self.loading_discover {
            return;
        }
        self.discover_error = None;
        self.load_discover(cx);
    }

    /// 推荐页失败终态的「重试」入口。
    ///
    /// 一次失败不能把入口永久锁死：只要不在装载中，重试就重新发起请求。
    pub fn retry_recommendation(&mut self, cx: &mut Context<Self>) {
        if self.loading_recommendation {
            return;
        }
        self.start_recommendation(true, cx);
    }

    pub(crate) fn begin_queue_switch(
        &mut self,
        origin: QueueOrigin,
        label: &str,
        cx: &mut Context<Self>,
    ) -> u64 {
        // 在装载成功后再应用新来源的播放模式，取消时保留原队列和随机轮次。
        self.queue_switch_seq = self.queue_switch_seq.wrapping_add(1);
        let switch_seq = self.queue_switch_seq;
        self.switching_queue = Some(origin.clone());
        self.switching_label = label.to_string();
        self.set_nav(
            if origin == QueueOrigin::Feed {
                Nav::Home
            } else {
                Nav::Lyrics
            },
            cx,
        );
        if self.lyrics_return_nav.is_none() {
            self.lyrics_return_nav = Some(Nav::Home);
        }
        // 队列仍保留到新来源就绪，但旧下载、引擎回执及快照都不能继续冒充已装载。
        self.play_seq = self.play_seq.wrapping_add(1);
        self.pending_engine_load = None;
        self.progress_token = None;
        self.engine.stop_and_forget();
        self.playing = false;
        self.pending_preload = None;
        self.pending_track = None;
        self.drop_progress_preview();
        self.clear_lyrics();
        self.playback_error = None;
        self.new_playback_round();
        switch_seq
    }

    /// 歌词滚动过渡的时长范围与换算。
    ///
    /// 固定时长在两种场景下都不对：换一句只挪 64px，280ms 会显得慢吞吞；
    /// 拖动进度条可能跨越几十句、好几千像素，同样 280ms 就变成"唰"一下闪过。
    /// 所以按距离伸缩，并夹在上下限之间。
    const LYRICS_SCROLL_MIN_MS: f32 = 180.0;
    const LYRICS_SCROLL_MAX_MS: f32 = 420.0;
    /// 每移动这么多像素就多给 1ms，其余由上下限约束。
    const LYRICS_SCROLL_MS_PER_PIXEL: f32 = 0.55;

    /// 按滚动距离算出这次过渡该用多久。
    fn lyrics_scroll_duration(distance: f32) -> std::time::Duration {
        let ms = (distance.abs() * Self::LYRICS_SCROLL_MS_PER_PIXEL)
            .clamp(Self::LYRICS_SCROLL_MIN_MS, Self::LYRICS_SCROLL_MAX_MS);
        std::time::Duration::from_secs_f32(ms / 1000.0)
    }

    /// 计算「让第 `index` 句停在歌词视口中心上方一行」所需的滚动偏移。
    ///
    /// 第一句特殊：不居中，改为对齐封面顶部（列表顶端），避免开头就把列表
    /// 滚进上方留白。
    ///
    /// 之前是「顶部 + 80px」，高亮句会整体偏上；列表首尾各留了半个视口的
    /// padding，所以第一句/最后一句也能滚到正中间。16px 是实测校准：
    /// 文字行的视觉重心略低于几何中心（汉字下沉、行高上下留白不对称）。
    fn lyrics_scroll_target(&self, index: usize) -> Option<f32> {
        // 对齐目标是**封面中心**：歌词视口与封面列在同一水平带内，
        // 但歌词视口本身不居中（受窗口布局影响），直接用视口中心会偏。
        // 封面在窗口里的垂直中心 = 播放区（窗口高 - 底部播放条）的中心。
        let viewport = self.lyrics_scroll.bounds();
        // 直接用滚动视口自身的中心（窗口坐标）：布局就是「左封面 + 右歌词」
        // 在同一水平带内居中排列，视口中心即封面中心；之前的窗口高换算把
        // 外层 padding 也算进去，反而造成固定偏移。
        // 再向上偏一行（单句行高 + 句间距）：官方播放页高亮句停在中线上方
        // 一行的位置，下方能看到下一句的走势；16px 是文字视觉重心的校准。
        const LYRIC_CENTER_OFFSET: f32 =
            crate::views::lyrics::LYRIC_ROW_GAP + crate::views::lyrics::LYRIC_LINE_HEIGHT + 16.0;
        // 队列展开后的上下布局歌词区很矮，固定偏移会把当前句顶到窗口边缘；
        // 按可用高度收窄偏移，保证上一句仍露在可视区内。
        let pane_height = f32::from(viewport.size.height);
        let line_pitch =
            crate::views::lyrics::LYRIC_ROW_GAP + crate::views::lyrics::LYRIC_LINE_HEIGHT;
        let center_offset = LYRIC_CENTER_OFFSET.min(((pane_height - line_pitch) * 0.25).max(0.0));
        let viewport_center = viewport.center().y - gpui::px(center_offset);
        let line_center = self.lyrics_scroll.bounds_for_item(index)?.center().y;
        // offset 为负表示内容上移：把该句中心推到视口中心上方一行。
        let distance = line_center - viewport_center;
        let target = -f32::from(distance);
        // 开场规则（issue #180 讨论）：歌词列表**先不动**——高亮句随播放
        // 一句句往下走；直到高亮句在**屏幕上**走到中线附近，才开始常规的
        // 中线跟随滚动。判定用的是「该句在**顶端偏移**下的屏幕位置」
        // （内容坐标 + intro_offset），不是当前滚动偏移下的位置：居中之后
        // 高亮句恰好压在跟随线上，若按当前偏移判定会翻转回顶端目标，
        // 两个目标间来回振荡（实测踩过）。顶端偏移是常量，判定结果与
        // 当前滚动无关，每句的结论恒定。
        // 顶端偏移：把第一句顶部推到视口顶部（滚掉列表的半屏 padding）。
        let first_top = self.lyrics_scroll.bounds_for_item(0)?.top();
        let intro_offset = f32::from(viewport.top() - first_top);
        // 「还在开场」的判定必须只依赖**内容几何**（每句的固定位置），不能依赖
        // 当前偏移：居中之后高亮句的屏幕位置恰好压在跟随线上，若用屏幕位置
        // 判定会在「顶端 ↔ 居中」两个目标间来回翻转（实测上下振荡）。
        // 用「该句在顶端偏移下的屏幕位置是否已越过跟随线」则与偏移无关，
        // 每句的判定结果恒定，越过线后自然切到居中跟随。
        let intro_screen_center = line_center + gpui::px(intro_offset);
        // 目标必须夹进**实际可滚动的范围**：短歌词（尤其只有几句）的尾部
        // 达不到理想目标时，偏移会被 gpui 钳在最大滚动量上，补间永远差一截，
        // 每帧都会重新起补间（表现为结尾句反复小幅抖动）。钳位后补间能落到
        // 终点，动画自然收敛。顶端目标同样钳位，保证开场判定与实际一致。
        // 可滚动范围直接用 gpui 量好的 `max_offset()`：它包含列表上下 padding。
        // 自己拿首尾句拼范围会漏掉 padding，把所有目标都钳成 0，歌词完全不滚
        // （实测踩过：0be11d2 的回归）。
        let max_scroll = f32::from(self.lyrics_scroll.max_offset().y).max(0.0);
        let clamp_to_range = |value: f32| value.clamp(-max_scroll, 0.0);
        // 第一句始终用顶端目标：折行成长句时首句中心在顶端偏移下会低于跟随线，
        // 走几何判定会把它滚出视口顶端，截掉句首。
        if index == 0 {
            return Some(clamp_to_range(intro_offset));
        }
        if intro_screen_center <= viewport_center {
            return Some(clamp_to_range(intro_offset));
        }
        Some(clamp_to_range(target))
    }

    /// 把歌词滚到指定句，**走过渡动画**。
    ///
    /// 定位：当前句的**垂直中心**对齐歌词视口中心（issue #180）。列表顶部
    /// 留了半屏空白，所以首句也能停在视口中间；不再使用顶部固定 80px 的偏上位置。
    ///
    /// 布局还没就绪时（切歌、拖动进度后的第一帧）记下目标句，由下一帧的
    /// `flush_pending_lyrics_scroll` 补上，避免歌词停在上一首的位置。
    ///
    /// 换句时整块歌词瞬移会显得很硬（即便只挪一行的高度），这里改成记下
    /// 起终点，由 [`Self::advance_lyrics_scroll_tween`] 在每帧里插值。
    pub(crate) fn scroll_lyrics_to(&mut self, index: usize) {
        // 动画进行中且**目标句没变**：直接返回，绝不能在动画途中重算目标。
        //
        // 这是"不丝滑"的根因。`bounds_for_item` 返回的是含滚动偏移的窗口坐标
        // （`layout_bounds` 内部会加 `element_offset()`），滚动过程中它每帧都在变。
        // 若每帧重算 target，就会一路追着"此刻追到哪"去改目标，
        // 形成一个正反馈：动画自己把自己的终点往后推，于是永远收不了尾，
        // 看起来像卡顿、或者最后一段突然刹住。
        //
        // 正确做法：目标句确定后就把目标**冻结**下来，等动画跑完再接受新目标。
        if let Some((_, _, _, _)) = self.lyrics_scroll_tween {
            if self.lyrics_scroll_tween_index == Some(index) {
                return;
            }
        }
        let Some(target) = self.lyrics_scroll_target(index) else {
            self.pending_lyrics_scroll = Some(index);
            return;
        };
        self.pending_lyrics_scroll = None;
        let current = f32::from(self.lyrics_scroll.offset().y);
        // 已经在目标位置（比如暂停时重复调用）：清掉动画即可。
        if (target - current).abs() < 0.5 {
            self.lyrics_scroll_tween = None;
            self.lyrics_scroll_tween_index = None;
            return;
        }
        // 起点取**当前实际偏移**而不是上一次的终点：中途换目标时能接得上，不会回弹。
        let duration = Self::lyrics_scroll_duration(target - current);
        self.lyrics_scroll_tween = Some((current, target, std::time::Instant::now(), duration));
        self.lyrics_scroll_tween_index = Some(index);
    }

    /// 推进歌词滚动的过渡动画；返回是否还需要下一帧。
    ///
    /// 缓动见 [`lyrics_scroll_ease`]（CSS `ease-out`）。
    pub(crate) fn advance_lyrics_scroll_tween(&mut self) -> bool {
        let Some((from, to, started, duration)) = self.lyrics_scroll_tween else {
            return false;
        };
        let elapsed = started.elapsed();
        let progress = (elapsed.as_secs_f32() / duration.as_secs_f32()).min(1.0);
        let eased = lyrics_scroll_ease(progress);
        let mut offset = self.lyrics_scroll.offset();
        offset.y = gpui::px(from + (to - from) * eased);
        self.lyrics_scroll.set_offset(offset);
        if progress >= 1.0 {
            self.lyrics_scroll_tween = None;
            self.lyrics_scroll_tween_index = None;
            false
        } else {
            true
        }
    }

    /// 中断进行中的歌词滚动动画（用户手动滚轮时调用）。
    pub(crate) fn cancel_lyrics_scroll_tween(&mut self) {
        self.lyrics_scroll_tween = None;
        self.lyrics_scroll_tween_index = None;
    }

    /// 歌词滚动是否还在过渡中。
    pub(crate) fn lyrics_scroll_animating(&self) -> bool {
        self.lyrics_scroll_tween.is_some()
    }

    /// 补做上一帧没能完成的歌词对齐。
    ///
    /// 切歌或拖动进度后，歌词可能还没完成布局，`bounds_for_item` 返回 `None`；
    /// 这里在渲染路径上重试一次，保证新歌词一出现就停在当前句。
    /// 不在歌词页时直接丢弃，避免每帧空转，也避免回到歌词页时跳到过期位置。
    pub(crate) fn flush_pending_lyrics_scroll(&mut self) {
        let Some(index) = self.pending_lyrics_scroll else {
            return;
        };
        if self.nav != crate::app::Nav::Lyrics || self.lyrics.is_empty() {
            self.pending_lyrics_scroll = None;
            return;
        }
        self.scroll_lyrics_to(index);
    }

    fn ensure_playback_assets(&mut self, cx: &mut Context<Self>) {
        if self.switching_queue.is_some() {
            return;
        }
        let Some(track) = self.current_track() else {
            return;
        };
        self.load_lyrics(track.clone(), false, cx);
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        self.ensure_original_cover(&track.cover, cx);
    }

    pub fn retry_playback_assets(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        // 文件清理不能阻塞渲染；完成后再作废内存表，避免重新读到旧文件。
        let settings = self.settings.clone();
        let url = track.cover.clone();
        let auth_epoch = self.auth_epoch;
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            session.invalidate_original_cover(&url);
            session.invalidate_cover_path(&url);
        });
        cx.spawn(async move |this, cx| {
            work.await;
            let _ = this.update(cx, |root, cx| {
                if auth_epoch != root.auth_epoch {
                    return;
                }
                root.cover_store.forget([track.cover.as_str()]);
                if root
                    .current_track()
                    .is_some_and(|current| current.id == track.id)
                {
                    root.load_lyrics(track, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 点击「推荐」：清空旧队列并切换到官方推荐队列。
    pub fn start_recommendation(&mut self, autoplay: bool, cx: &mut Context<Self>) {
        if self.loading_recommendation || self.settings.cookie.trim().is_empty() {
            return;
        }
        // 开发/验证便利：`SODAM_PENDING_START=1` 时，推荐队列一律只装载、不自动开播，
        // 走的正是「进队列自动装载第一首」那条路（票 #109）。
        //
        // 平时这条路只有启动时那一次调用会走到，第一首由服务端给，不可播的样本未必排在
        // 第一位，验收就只能碰运气；挂上这个开关后，点左栏「推荐」或失败后的「重试」都会
        // 停在待播状态，可以反复验证。和 `SODAM_QUERY` / `SODAM_NAV` 同级：不设就等于不存在。
        // 听歌模式不在这里改：它的「点进去就播」是既有语义。
        let autoplay = autoplay && std::env::var("SODAM_PENDING_START").is_err();
        self.loading_recommendation = true;
        // 重试时先把上一次的失败终态清掉：页面要回到加载态，而不是一边加载
        // 一边还挂着上一轮的失败提示。
        self.recommendation_error = None;
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);
        let load_seq = self.recommendation_load_seq;
        // 切队列前先看看队列里是不是上一次的推荐内容，失败时保住它，不用开空白页。
        let cached = self.queue_origin == QueueOrigin::Feed && !self.queue.is_empty();
        let switch_seq = self.begin_queue_switch(QueueOrigin::Feed, self.tr("推荐队列"), cx);
        // 记下"装载期间界面有没有被换走"的基线。快照必须取在
        // `begin_queue_switch` 之后：把界面带到加载页是这个装载自己的动作，
        // 之后再变代数才说明人换了页面。
        let load_nav_seq = self.nav_seq;
        self.set_status_text(self.tr("正在加载推荐队列…"));
        cx.notify();

        let settings = self.settings.clone();
        let played_media = self.play_reporter.played_media();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_start(&Session::new(settings), &played_media)
        });
        cx.spawn(async move |this, cx| {
            // 请求本身没设截止时间，断网时 HTTP 可能等很久。这里加一层兜底：
            // 到点就算失败，把 loading 终结为可操作的失败态，而不是让一个全局布尔
            // 把导航入口锁死（#55）。超时不算过期，所以靠 load_seq 而不是请求序号判定。
            //
            // `work` 是 gpui 的 `Task`，drop 它会取消后台任务；所以超时后必须把它
            // `detach()` 掉，让请求继续跑完（结果没人收，也不会写回界面）。
            let mut work = work;
            let result = first_of(
                &mut work,
                cx.background_executor().timer(RECOMMENDATION_DEADLINE),
            )
            .await;
            if result.is_none() {
                work.detach();
            }
            let _ = this.update(cx, |root, cx| {
                root.recommendation_load_settled(
                    RecommendationLoadTicket {
                        load_seq,
                        load_nav_seq,
                        switch_seq,
                    },
                    cached,
                    autoplay,
                    result,
                    cx,
                );
            });
        })
        .detach();
    }

    /// 推荐装载回调的落账：请求序号、换队认领、页面接管三级判定后，
    /// 成功就换上推荐队列，失败 / 超时进可重试的终态。
    fn recommendation_load_settled(
        &mut self,
        ticket: RecommendationLoadTicket,
        cached: bool,
        autoplay: bool,
        result: Option<anyhow::Result<sodam_core::library::RecommendedStart>>,
        cx: &mut Context<Self>,
    ) {
        let RecommendationLoadTicket {
            load_seq,
            load_nav_seq,
            switch_seq,
        } = ticket;
        // 已有更新的装载请求：本次结果作废，但**不能碰 loading 与切换态**。
        if self.recommendation_load_seq != load_seq {
            return;
        }
        self.loading_recommendation = false;
        // 这轮已经不归自己了（用户自己换了队，或者更晚的装载接手了）：
        // 成功也好失败也好都不许说话——失败报出去会写进 `recommendation_error`，
        // 下次进推荐页反而要人手点重试。
        if !self.clear_own_queue_switch(switch_seq) {
            cx.notify();
            return;
        }
        // 页面也是判据：从播放页出去别处、又自己绕回来，不是「他一直没走开」，
        // 只是恰好停在同一页上。全程没换过页才接管。
        let take_over = if self.nav_seq == load_nav_seq {
            ViewTakeover::Take
        } else {
            ViewTakeover::Keep
        };
        match result {
            Some(Ok(start)) => {
                self.recommendation_error = None;
                self.activate_recommended_queue(
                    start.source,
                    start.tracks,
                    self.tr("推荐"),
                    autoplay,
                    LoadTicket {
                        take_over,
                        switch_seq,
                    },
                    cx,
                );
            }
            Some(Err(err)) => {
                let message = self.failure_text("加载推荐队列失败", &err, REMOTE_TEXT);
                self.recommendation_failed(message, cached, take_over, cx);
            }
            None => {
                let message = self.tr(REMOTE_TEXT).to_string();
                // 超时是「界面不再等它」，不是请求已结束：底层请求会自己跑完，
                // 结果被 load_seq 丢弃。日志说清楚免得后续排查误读。
                self.log_failure(
                    "加载推荐队列超时（界面已停止等待）",
                    format_args!("deadline={}s", RECOMMENDATION_DEADLINE.as_secs()),
                );
                self.recommendation_failed(message, cached, take_over, cx);
            }
        }
        cx.notify();
    }

    /// 推荐队列装载失败后的统一落地：进入**可重试的终端态**，而不是停在转圈页。
    ///
    /// 网络错误 / 超时 / 无数据三种情况都走这里。调用点已经用 `load_seq` 过滤过
    /// 过期结果，所以这里不再判断请求序号。`take_over` 为 `Keep` 表示界面已经被
    /// 人换走了：失败只汇报，不把他拽到推荐页。
    fn recommendation_failed(
        &mut self,
        message: String,
        had_cached_recommendation: bool,
        take_over: ViewTakeover,
        cx: &mut Context<Self>,
    ) {
        self.recommendation_error = Some(message.clone());
        if matches!(take_over, ViewTakeover::Take) {
            // 上次成功加载的推荐内容还在队列里就留着，别把可用内容清空。
            //
            // 注意：`begin_queue_switch` 已经把引擎停了，所以这里只是**保住列表**，
            // 不会自动续播；用户点重试或播放才重新出声。
            if !had_cached_recommendation {
                self.recommendation = None;
                self.queue = Queue::new(Vec::new());
                // 队列都没了，上一轮的扫描游标与「整圈无候选」结论不再成立。
                self.new_playback_round();
                self.queue_origin = QueueOrigin::None;
                self.played_history.clear();
                self.pending_track = None;
                self.sync_queue_cache();
            }
            self.set_nav(Nav::Home, cx);
        }
        self.notify_error_once("recommendation-load-failed", message);
    }

    /// 听歌模式探索卡：歌单走歌单曲队，电台走 FeedRadioTracks。
    pub fn start_scene_card(
        &mut self,
        card: sodam_core::library::SceneCard,
        cx: &mut Context<Self>,
    ) {
        match card.kind {
            sodam_core::library::SceneCardKind::Playlist => {
                self.start_scene_playlist(card.playlist, cx);
            }
            sodam_core::library::SceneCardKind::Radio => {
                let Some(radio) = card.radio.clone() else {
                    return;
                };
                // 连着点第二张卡不算错：每次装载有自己的票，先回来那次认领不到就整份
                // 丢掉，用不着在门口把用户的点击拦掉（拦了也不给提示，像是没反应）。
                let switch_origin = QueueOrigin::Radio(radio.radio_id.clone());
                let switch_seq = self.begin_queue_switch(switch_origin, &card.playlist.title, cx);
                let load_nav_seq = self.nav_seq;
                // 换到别的源：推荐流那条线的在飞请求（装载和分页）一起作废，否则
                // 迟到的下一页会把推荐歌追进电台队列，心跳还会接着往里加。被作废的
                // 装载回来会直接 return，不会替我们清加载态，所以这里自己收。
                self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);
                self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
                self.loading_recommendation = false;
                self.set_status(
                    "正在加载电台「{}」…",
                    std::slice::from_ref(&card.playlist.title),
                );
                cx.notify();

                let settings = self.settings.clone();
                let played_media = self.play_reporter.played_media();
                let work = cx.background_spawn(async move {
                    let session = Session::new(settings);
                    sodam_core::library::radio_tracks(&session, &radio, &played_media)
                });
                cx.spawn(async move |this, cx| {
                    let result = work.await;
                    let _ = this.update(cx, |root, cx| {
                        root.scene_radio_load_settled(
                            switch_seq,
                            load_nav_seq,
                            card.playlist,
                            result,
                            cx,
                        );
                    });
                })
                .detach();
            }
        }
    }

    /// 电台装载回调的落账：认领到这次换队才换队列、进歌词页开播；
    /// 认领不到整份丢掉——加载态归更晚那次装载，队列和页面都不动。
    fn scene_radio_load_settled(
        &mut self,
        switch_seq: u64,
        load_nav_seq: u64,
        playlist: PlaylistItem,
        result: anyhow::Result<Vec<TrackItem>>,
        cx: &mut Context<Self>,
    ) {
        if self.clear_own_queue_switch(switch_seq) {
            match result {
                Ok(tracks) if !tracks.is_empty() => {
                    self.replace_queue_with_loaded_tracks(
                        tracks,
                        QueueOrigin::Radio(playlist.id),
                        cx,
                    );
                }
                Ok(_) => {
                    // 引擎已经停了、队列没换：留在歌词页就是一首不响的旧歌，
                    // 页面上也没有重试入口。和歌单那条一致，回到有重试的页面。
                    if self.nav_seq == load_nav_seq {
                        self.set_nav(Nav::Scenes, cx);
                    }
                    let message = self.localized(
                        "电台「{}」没有可播放曲目",
                        std::slice::from_ref(&playlist.title),
                    );
                    self.notify_warning_once("radio-empty", message);
                }
                Err(err) => {
                    if self.nav_seq == load_nav_seq {
                        self.set_nav(Nav::Scenes, cx);
                    }
                    let message = self.failure_text("加载电台失败", &err, REMOTE_TEXT);
                    self.notify_error_once("radio-load-failed", message);
                }
            }
        }
        cx.notify();
    }

    /// 听歌模式探索卡：直接播放整张歌单，不进入详情页。
    pub fn start_scene_playlist(&mut self, playlist: PlaylistItem, cx: &mut Context<Self>) {
        let return_nav = self.nav;
        let switch_origin = QueueOrigin::Playlist(playlist.id.clone());
        let switch_seq = self.begin_queue_switch(switch_origin, &playlist.title, cx);
        let load_nav_seq = self.nav_seq;
        // 换到别的源：推荐流那条线的在飞请求（装载和分页）一起作废，否则迟到的
        // 下一页会把推荐歌追进这张歌单的队列。被作废的装载回来会直接 return，
        // 不会替我们清加载态，所以这里自己收。
        self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        self.loading_recommendation = false;
        self.set_status("正在加载歌单「{}」…", std::slice::from_ref(&playlist.title));
        cx.notify();

        let settings = self.settings.clone();
        let playlist_id = playlist.id.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::playlist_tracks(&session, &playlist_id)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.scene_playlist_load_settled(
                    switch_seq,
                    load_nav_seq,
                    return_nav,
                    playlist,
                    result,
                    cx,
                );
            });
        })
        .detach();
    }

    /// 歌单装载回调的落账：认领到这次换队才换队列、进歌词页开播；
    /// 认领不到整份丢掉——加载态归更晚那次装载，队列和页面都不动。
    fn scene_playlist_load_settled(
        &mut self,
        switch_seq: u64,
        load_nav_seq: u64,
        return_nav: Nav,
        playlist: PlaylistItem,
        result: anyhow::Result<Vec<TrackItem>>,
        cx: &mut Context<Self>,
    ) {
        if self.clear_own_queue_switch(switch_seq) {
            match result {
                Ok(tracks) if !tracks.is_empty() => {
                    self.replace_queue_with_loaded_tracks(
                        tracks,
                        QueueOrigin::Playlist(playlist.id),
                        cx,
                    );
                }
                Ok(_) => {
                    // 停在歌词页上既没声音也没入口，回到发起装载的页面。
                    // 只在人还停在本次装载带出来的那一页时才跳：他要是自己去翻
                    // 别的页面了，这一个迟到的结果不该把他拽回来。
                    if self.nav_seq == load_nav_seq {
                        self.set_nav(return_nav, cx);
                    }
                    self.set_status(
                        "歌单「{}」没有可播放曲目",
                        std::slice::from_ref(&playlist.title),
                    );
                }
                Err(err) => {
                    if self.nav_seq == load_nav_seq {
                        self.set_nav(return_nav, cx);
                    }
                    let message = self.failure_text("加载歌单失败", &err, REMOTE_TEXT);
                    self.notify_error_once("playlist-load-failed", message);
                }
            }
        }
        cx.notify();
    }

    /// 装载成功的共同落账：换队列、清播放账、记来源、收封面、进歌词页、开播。
    ///
    /// `origin` 是这次装载自己的来源，由调用方在认领成功之后传入——
    /// helper 本身不认领，谁调它谁已经认领过了。
    fn replace_queue_with_loaded_tracks(
        &mut self,
        tracks: Vec<TrackItem>,
        origin: QueueOrigin,
        cx: &mut Context<Self>,
    ) {
        self.queue.replace(tracks, 0);
        if origin.is_feed_like() {
            self.queue.mode = PlayMode::ListLoop;
        }
        self.played_history.clear();
        self.playback_error = None;
        self.new_playback_round();
        self.queue_origin = origin;
        self.carousel.fresh_is_queue = false;
        self.recommendation = None;
        self.sync_queue_cache();
        let covers: Vec<String> = self
            .queue
            .tracks()
            .iter()
            .map(|track| track.cover.clone())
            .collect();
        self.ensure_covers(&covers, cx);
        self.open_lyrics(cx);
        self.start_track(true, cx);
    }

    /// 官方推荐队列的动态加载：当前歌后方少于 6 首时由心跳触发。
    pub(crate) fn load_more_recommendation(&mut self, manual: bool, cx: &mut Context<Self>) {
        // 换队没落地之前，不管换到哪都先不分页：这一页发出去，回来时队列已经
        // 不属于它了。
        if self.switching_queue.is_some() {
            return;
        }
        let Some(source) = self.recommendation.clone() else {
            return;
        };
        // 队列已经不是推荐流那一份了（用户自己点了搜索/歌单/电台）：这条源作废，
        // 否则还不够 6 首时心跳会把旧的推荐歌追进用户自己的队列。
        if !self.queue_origin.is_feed_like() {
            return;
        }
        if !source.has_more || self.loading_recommendation || self.settings.cookie.trim().is_empty()
        {
            return;
        }
        // 推荐流要保证「接下来还有足够的歌可播」：
        //
        // * 列表循环：按顺序剩余量算，和原来一致；
        // * 随机播放：下一首在整个队列里随机挑，所以按「总长度」算；
        // * 单曲循环：一直播当前这首，不需要追加，直接放行。
        let remaining = match self.queue.mode {
            sodam_core::queue::PlayMode::ListLoop => {
                self.queue.len().saturating_sub(self.queue.index() + 1)
            }
            sodam_core::queue::PlayMode::Shuffle => self.queue.len(),
            sodam_core::queue::PlayMode::RepeatOne => {
                self.loading_recommendation = false;
                return;
            }
        };
        if !manual && remaining >= 6 {
            return;
        }

        self.loading_recommendation = true;
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        let request_seq = self.recommendation_request_seq;
        self.set_status_text(self.tr("正在加载更多推荐…"));
        cx.notify();

        let settings = self.settings.clone();
        let played_media = self.play_reporter.played_media();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_append(&Session::new(settings), &source, &played_media)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.recommendation_request_seq != request_seq {
                    return;
                }
                root.loading_recommendation = false;
                // 换队之后这条源就作废了：队列已经换成用户自己挑的那份，迟到的这一页
                // 不许再 append 进去。
                if !root.queue_origin.is_feed_like() {
                    return;
                }
                match result {
                    Ok(batch) => {
                        let added = root.queue.append(batch.tracks);
                        root.recommendation = Some(batch.source);
                        root.sync_queue_cache();
                        let covers: Vec<String> = root
                            .queue
                            .tracks()
                            .iter()
                            .skip(root.queue.len().saturating_sub(added))
                            .map(|track| track.cover.clone())
                            .collect();
                        root.ensure_covers(&covers, cx);
                        root.set_status("推荐队列已追加 {} 首", &[added.to_string()]);
                    }
                    Err(err) => {
                        let message = root.failure_text("加载更多推荐失败", &err, REMOTE_TEXT);
                        root.notify_warning_once("recommendation-more-failed", message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 账号身份变化：不可播结论与逐曲冷却都属于旧身份，必须一起作废。
    ///
    /// 三个入口（重新登录成功、账号信息刷新、退出登录）都走这里，避免只清其中一张表；
    /// 同时推进 `auth_epoch`，让在途预取回来时知道自己属于旧身份。
    fn invalidate_identity_conclusions(&mut self) {
        self.auth_epoch = self.auth_epoch.wrapping_add(1);
        self.unplayable.clear();
        self.prefetch_cooldown_since.clear();
        self.clear_round_exhaustion();
        // 升级去重表跟着身份走：换号后同一首同一档位在新账号下要能再试一次。
        // 正在跑的批量下一首之前会看到代数变了，自己停。
        self.cache_upgrade_attempted.observe_epoch(self.auth_epoch);
    }

    /// 退出登录：落盘成功后清除 Cookie 并回到未登录状态；落盘失败保持登录。
    ///
    /// 播放和队列一并停止，避免旧账号的歌单/收藏继续留在界面上；
    /// 封面本地缓存只按 URL 索引，可以复用，不涉及凭据。
    ///
    /// 落盘放后台线程：磁盘慢或写锁被占时界面不跟着卡（#197）。
    pub fn logout(&mut self, cx: &mut Context<Self>) {
        // 落盘期间再点只算一次：不起第二个保存，也不把状态清理跑两遍。
        // 正在排队退出时也不接新的登出：退出流程只等它开始那一刻已有的保存，
        // 这时候再起一个新保存没人等，慢盘上会带着旧 Cookie 退出（#197）。
        if self.logout_in_flight || self.quit_gate.is_saving() {
            return;
        }
        // 登出不再需要单独作废「签名保存队列」：所有保存已并入 settings_writer，
        // 登出摘 Cookie 的回执排在已到达的快照之后，且排队快照写盘时 Cookie
        // 一律取盘上那份（#259）——登出后再慢一拍落盘的旧快照也带不回旧身份。
        // 点登出时拍一份快照：盘上读不出来时拿它兜底（真正写盘时会摘掉 Cookie）。
        let logout_snapshot = self.settings.clone();
        // 结果回来时对一下 Cookie：期间登录成功、换了账号或被热重载清掉，
        // 这次结果都属于旧身份，整条丢掉，不能拿它清身份。
        //
        // 这里不看 `auth_epoch`：同账号的会员状态刷新也会推进它，
        // 那种情况身份没变，登出该照常完成（#197）。
        let logout_cookie = self.settings.cookie.clone();

        // 先落盘、成功后再清身份：落盘失败时保持「还在登录」，免得内存已登出、
        // 磁盘还留着旧 Cookie，热重载下一轮又把身份放回来（#192）。
        //
        // 写盘在锁里读盘上最新配置、只摘 Cookie 再写回：盘上的 Cookie 已经不是
        // 点击时那个就整次跳过，不会拿旧快照盖掉换进来的新身份，也不吃掉
        // 保存期间改过的主题、音量等字段（#197）。
        // 摘 Cookie 这一步也排进写队列：退出应用只等一个 flush，它自然包含在内（#259）。
        let expected_cookie = logout_cookie.clone();
        let save = self
            .settings_writer
            .sign_out(logout_snapshot, expected_cookie);
        self.logout_in_flight = true;
        // 点下去就记进退出闸门的账：落盘、清界面、删旧身份快照都算这一件。
        // 只在落盘回调里记的话，「点完登出立刻退」会从缝里漏掉。
        let quit_guard = SceneCleanupGuard::begin(&self.scene_cleanup_pending);
        // 慢盘时保存要等一会儿，先给一句反馈，别让点击看起来没反应。
        self.set_status_text(self.tr("正在退出登录…"));
        cx.notify();
        // 任务不留在 `Root` 上：落盘本身排在队列里，退出时 `flush()` 会等到它写完。
        cx.spawn(async move |this, cx| {
            let outcome = save.await;
            let _ = this.update(cx, |root, cx| {
                root.logout_in_flight = false;
                if root.settings.cookie != logout_cookie {
                    // 保存期间换过身份：这份结果已经过期，丢掉，不能拿来清身份。
                    // 状态行还挂着「正在退出登录…」：现在确实没登录就改回一句实话，
                    // 换了别的账号则让登录流程自己的状态行留着。
                    if root.settings.cookie.trim().is_empty() {
                        root.set_status_text(root.tr("已退出登录"));
                    }
                    cx.notify();
                    return;
                }
                let done = match outcome {
                    Ok(SignOut::Done) => {
                        // 本次运行里明确登出过：热重载不能再让 `SODA_COOKIE` 把身份补回来（#192）。
                        // 记号不落盘，重启后仍按环境变量启动。
                        root.env_cookie_opted_out = true;
                        // 只在内存里摘掉 Cookie：保存期间改过的其它设置（音量、日志等）
                        // 不跟着回滚到点击那一刻的快照。
                        root.settings.cookie.clear();
                        // 盘上已经写成登出状态，这里只重建会话，不再写一次盘。
                        if let Some(session) = root.session.as_mut() {
                            session.adopt(root.settings.clone());
                        }
                        // 队列里要是还攒着登出前拍的快照，也不用在这里补一次确认写：
                        // 排队落盘的 Cookie 一律沿用盘上那份（`Settings::save_queued_to`），
                        // 盘上已经空了，怎么写都带不回旧身份（#259）。
                        true
                    }
                    Ok(SignOut::IdentityChanged) => {
                        // 盘上身份已经变了，这次写入被跳过：什么都不改，
                        // 等热重载或登录流程把它们自己的状态行发出来。
                        false
                    }
                    Err(err) => {
                        // 错误提示会把状态行里的「正在退出登录…」换成同一句失败文案。
                        root.notify_error_once(
                            "logout-save-failed",
                            root.failure_text(
                                "保存退出登录状态",
                                &err,
                                "退出登录失败，账号仍保持登录；检查配置文件能否写入后重试。",
                            ),
                        );
                        false
                    }
                };
                if done {
                    // 登出已落盘：播放、上报账本、队列和账号态都由
                    // clear_identity_state 一次清干净，旧账号的曲目和历史
                    // 不跟着下一个登录的人走。快照清理排在后台，
                    // 退出闸门（`request_quit`）数着它，退出前一定等它跑完。
                    root.clear_identity_state(&logout_cookie, cx);
                    // 备份不用在这里再写一次：保存本身在写锁内已经刷新过（#185）。
                    if sodam_core::config::env_cookie_present() {
                        root.set_status_text(root.tr(
                            "已退出登录；要彻底退出请取消环境变量 SODA_COOKIE，否则重启会重新登录",
                        ));
                    } else {
                        root.set_status_text(root.tr("已退出登录"));
                    }
                }
                cx.notify();
            });
            // 界面清理已经交接完（清快照自己有下一件挂在账上），这一件划掉。
            drop(quit_guard);
        })
        .detach();
    }

    /// 场景页内容按账号给：登出、换号都清掉，在飞的回调按序号丢弃。
    fn reset_scene_state(&mut self) {
        self.scene_modes_seq = self.scene_modes_seq.wrapping_add(1);
        self.scene_cards_seq = self.scene_cards_seq.wrapping_add(1);
        self.scenes = Arc::new(Vec::new());
        self.scene_cards = Arc::new(Vec::new());
        self.reset_discovery();
        self.scene_modes_state = SceneModesState::Idle;
        self.scene_modes_origin = SceneModesOrigin::Empty;
        self.scene_modes_refresh_failed = false;
        self.scene_modes_obtained_at = None;
        self.scene_modes_preload_seq = self.scene_modes_preload_seq.wrapping_add(1);
        self.scene_modes_preload_pending = false;
        self.loading_scene_cards = false;
        self.scene_cards_failed = false;
        self.sync_scenes_list();
    }

    /// 换了登录身份后把旧账号的播放侧状态收干净（登录成功与登出共用）。
    ///
    /// * 上报器换账本：曲目、历史、播放状态、`user_id` 一并清掉；
    /// * 引擎停止并清掉曲目身份（登录会停掉当前播放）；
    /// * 在途装载全部作废：点播下载、引擎装载、进度计时、换队（推荐 / 歌单 / 电台）；
    /// * 旧账号的播放错误、落闸状态、连续失败计数和推荐失败文案不带到新账号。
    fn reset_playback_for_new_identity(&mut self) {
        let forget_seq = self.engine.stop_and_forget();
        self.play_reporter
            .reset_identity(self.settings.clone(), forget_seq);
        self.pending_engine_load = None;
        self.progress_token = None;
        self.playback_error = None;
        self.pending_preload = None;
        self.queue_origin = QueueOrigin::None;
        self.recommendation = None;
        // 首页直接读这个字段显示；留着会让新账号一进门就看到旧账号的失败屏。
        self.recommendation_error = None;
        self.playing = false;
        // 旧账号落闸 / 连败计数是它自己的播放预算，不能算到新账号头上。
        self.playback_halted = false;
        self.consecutive_failures = 0;
        self.pending_track = None;
        // 旧账号留下的「刚恢复播放」标记不能叫醒新账号的重绘。
        self.lyrics_resume_pending = false;
        self.clear_lyrics();
        self.playback_cover = Default::default();
        self.play_seq = self.play_seq.wrapping_add(1);
        self.abandon_queue_switch();
    }

    /// 旧身份的界面状态清理：播放停住、队列与账号/收藏清空、回到设置页。
    ///
    /// 退出登录与「外部把 Cookie 清空了」（热重载）共用这一份，不做保存。
    /// `departing_login` 是离开的那个登录凭据：快照按它算键，只清自己那一份。
    ///
    /// 快照清理排后台、detach 掉：不占渲染线程，也不会被谁顺手丢掉而悄悄不删。
    /// 退出闸门（`request_quit`）数着还没跑完的清理任务，退出前等它。
    fn clear_identity_state(&mut self, departing_login: &str, cx: &mut Context<Self>) {
        // 播放侧的动作和重新登录共用一个入口：连快照里的曲目身份一起清，
        // 在途装载（点播 / 换队）也一并按序号作废。
        self.reset_playback_for_new_identity();
        // 不可播结论与逐曲冷却按账号 × 会话隔离：退出后旧账号的结论一条都不留。
        // 在途预取回来后按代数丢弃，不能再写回这些已经清空的表。
        self.invalidate_identity_conclusions();
        self.queue = Queue::new(Vec::new());
        self.played_history.clear();
        self.sync_queue_cache();

        // 听歌模式快照是身份私有数据：排后台删，不占渲染线程。
        // 只删离开的那一份（同一个缓存根下可能刚有别的账号写了自己的快照）；
        // 退出闸门数着还没跑完的个数，退出前一定等它。
        let guard = SceneCleanupGuard::begin(&self.scene_cleanup_pending);
        let departing_login = departing_login.to_owned();
        cx.background_spawn(async move {
            let _guard = guard;
            sodam_core::scene_cache::remove_scene_modes_for(&departing_login)
        })
        .detach();
        self.account = None;
        if self.nav == Nav::Settings {
            self.refresh_upgrade_estimate(cx);
        }
        self.login = LoginState::Idle;
        self.login_modal_open = false;
        self.reset_modal_focus_state();
        self.results = Arc::new(Vec::new());
        self.searching = false;
        self.playlists.clear();
        self.library_load_failed = false;
        self.liked = Arc::new(Vec::new());
        self.liked_ids = Arc::new(HashSet::new());
        self.liked_ids_failed = false;
        self.liked_loaded = false;
        self.close_playlist_detail();
        self.track_menu = None;
        self.queue_menu = None;
        // 听歌模式是按账号给的内容：换号不清，新账号会先看到上一个账号的常用模式。
        self.reset_scene_state();
        self.set_nav(Nav::Settings, cx);
    }

    /// 详情列表内的加载更多分发。
    pub fn load_more_detail(&mut self, cx: &mut Context<Self>) {
        if self.nav == Nav::Artist {
            self.load_more_artist_tracks(cx);
        }
    }

    /// 队列抽屉内部滚动由 `UniformListScrollHandle` 的 `base_handle` 驱动，
    /// 抽出来当成一个普通 `ScrollHandle` 用，避免到处穿透 `UniformListScrollHandle` 内部。
    fn queue_base_handle(&self) -> gpui::ScrollHandle {
        self.queue_scroll.0.borrow().base_handle.clone()
    }

    /// 搜索页「歌曲」列表也是虚拟列表，同样借 `base_handle` 做像素滚动。
    fn search_tracks_base_handle(&self) -> gpui::ScrollHandle {
        self.search_tracks_scroll.0.borrow().base_handle.clone()
    }

    /// 把 GPUI 的滚动偏移换成「离顶部距离」。
    /// 偏移是负的：0 在最顶上，越往下滚越负。
    fn top_from_offset(handle: &gpui::ScrollHandle) -> f32 {
        -f32::from(handle.offset().y)
    }

    /// 把「离顶部距离」写回 GPUI 的滚动偏移；横轴保持不变。
    fn offset_with_top(
        mut offset: gpui::Point<gpui::Pixels>,
        top: f32,
    ) -> gpui::Point<gpui::Pixels> {
        offset.y = gpui::px(-top);
        offset
    }

    /// 普通滚动句柄目标（设置页、队列、搜索页、歌词页）。
    /// 六个变高虚拟列表不走这里，它们只吃增量。
    fn drag_scroll_handle(&self, target: DragTarget) -> Option<gpui::ScrollHandle> {
        Some(match target {
            DragTarget::Settings => self.settings_scroll.clone(),
            DragTarget::Queue => self.queue_base_handle(),
            DragTarget::SearchGroups => self.search_groups_scroll.clone(),
            DragTarget::SearchTracks => self.search_tracks_base_handle(),
            DragTarget::SearchArtists => self.search_artists_scroll.clone(),
            DragTarget::SearchAlbums => self.search_albums_scroll.clone(),
            DragTarget::SearchPlaylists => self.search_playlists_scroll.clone(),
            DragTarget::PlaylistGrid => self.playlist_grid_scroll.clone(),
            DragTarget::Lyrics => self.lyrics_scroll.clone(),
            _ => return None,
        })
    }

    /// 各变高虚拟列表的独立滚动状态。
    fn drag_list_state(&self, target: DragTarget) -> Option<&gpui::ListState> {
        Some(match target {
            DragTarget::Scenes => &self.scenes_list,
            DragTarget::Discover => &self.discover_list,
            DragTarget::LikedDetail => &self.liked_detail_list,
            DragTarget::LibraryDetail => &self.library_detail_list,
            DragTarget::SearchPlaylistDetail => &self.search_playlist_detail_list,
            DragTarget::ArtistDetail => &self.artist_detail_list,
            DragTarget::AlbumDetail => &self.album_detail_list,
            _ => return None,
        })
    }

    /// 这个目标眼下离顶部多远。
    fn drag_top(&self, target: DragTarget) -> f32 {
        if let Some(handle) = self.drag_scroll_handle(target) {
            return Self::top_from_offset(&handle);
        }
        if let Some(list) = self.drag_list_state(target) {
            return -f32::from(list.scroll_px_offset_for_scrollbar().y);
        }
        0.0
    }

    /// 这个目标最多能滚多远。
    /// 变高列表用的是「已测量高度」，会随滚动变大；差的那段靠下一帧补（#168）。
    fn drag_max_top(&self, target: DragTarget) -> f32 {
        if let Some(handle) = self.drag_scroll_handle(target) {
            return f32::from(handle.max_offset().y);
        }
        if let Some(list) = self.drag_list_state(target) {
            return f32::from(list.max_offset_for_scrollbar().y);
        }
        0.0
    }

    /// 把「离顶部距离」写回目标：普通句柄写绝对偏移，列表按增量滚。
    fn apply_drag_top(&self, target: DragTarget, top: f32) {
        if let Some(handle) = self.drag_scroll_handle(target) {
            handle.set_offset(Self::offset_with_top(handle.offset(), top));
            return;
        }
        if let Some(list) = self.drag_list_state(target) {
            let delta = top - self.drag_top(target);
            list.scroll_by(gpui::px(delta));
        }
    }

    /// 结束当前拖动（不管是哪个目标），帧循环的计时也一并清掉。
    pub(crate) fn finish_middle_drag(&mut self) {
        self.middle_drag.finish();
        self.middle_drag_last_frame = None;
    }

    /// 只结束「正好是这个目标」的拖动。
    /// 异步回调迟到时，用户可能已经在别的列表上开拖了，不能一把全停。
    pub(crate) fn finish_middle_drag_for(&mut self, target: DragTarget) {
        if self.middle_drag.target() == Some(target) {
            self.finish_middle_drag();
        }
    }

    /// 上报「中键按下」：记下起点和这个区域当时的滚动位置。
    fn begin_middle_drag_on(&mut self, target: DragTarget, y: f32) {
        // 上一次手势的帧计时可能还留着；新按下就清掉，首帧从 dt = 0 起步。
        self.middle_drag_last_frame = None;
        let top = self.drag_top(target);
        let nav = self.nav;
        self.middle_drag.begin(y, top, nav, target);
    }

    /// 设置页上报「中键按下」。
    pub(crate) fn begin_middle_drag(&mut self, y: f32) {
        self.begin_middle_drag_on(DragTarget::Settings, y);
    }

    /// 队列抽屉上报「中键按下」。
    pub(crate) fn begin_middle_drag_queue(&mut self, y: f32) {
        self.begin_middle_drag_on(DragTarget::Queue, y);
    }

    /// 搜索页各个列表和歌单网格上报「中键按下」，按 `target` 分清是谁。
    pub(crate) fn begin_middle_drag_for(&mut self, target: DragTarget, y: f32) {
        self.begin_middle_drag_on(target, y);
    }

    /// 歌词页上报「中键按下」：只记下起点和歌词当时的滚动位置。
    ///
    /// 这里**不动**自动跟唱：按下没拖（或者抖动不到 2px）就什么都不该发生，
    /// 让位留到真正滚起来那一刻（见 [`Self::middle_drag_move`]）。
    /// 按下到首次移动之间补间还会推进列表；起步前的每次移动都会按此刻偏移重定锚点（#169）。
    pub(crate) fn begin_middle_drag_lyrics(&mut self, y: f32) {
        self.begin_middle_drag_on(DragTarget::Lyrics, y);
    }

    /// 用户自己动手了（滚轮或中键拖动）：先停 5 秒自动跟唱，再停掉滚动动画。
    ///
    /// 两处入口共用同一份逻辑，行为保持一致：跟唱停 5 秒是官方的手感，
    /// 而动画不停会和手势抢同一个偏移，看起来就是拖一下被拽回去一下。
    pub(crate) fn pause_lyrics_follow(&mut self) {
        self.pending_lyrics_scroll = None;
        self.lyrics_user_scroll_until =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
        self.cancel_lyrics_scroll_tween();
    }

    /// 中键按着移动时更新指针位置（#182）。
    ///
    /// 距离驱动语义下指针只决定速度，不直接决定位置；位置的推进由帧循环
    /// （`Root::render` 每帧的 [`Self::advance_middle_drag_scroll`]）负责，
    /// 指针停住不动也继续滚。刚越过死区那一刻歌词页先让位一次，
    /// 之后的持续让位由帧循环每帧续。
    pub(crate) fn middle_drag_move(
        &mut self,
        y: f32,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.middle_drag.target() else {
            return;
        };
        let already_scrolling = self.middle_drag.is_scrolling();
        let is_lyrics = target == DragTarget::Lyrics;
        let nav = self.nav;
        let window_active = window.is_window_active();
        // 歌词页按下后，自动跟唱补间仍可能推进列表；起步前每次移动都按此刻的真实偏移
        // 重定积分起点，真正越过死区时从最新位置开始，首帧不跳（#169）。
        // 起步后积分起点不能再改，重定只会空转，直接跳过（#189）。
        if is_lyrics && !already_scrolling {
            let top = self.drag_top(target);
            self.middle_drag
                .rebase_unstarted_top(top, nav, window_active);
        }
        let just_started = self.middle_drag.update_pointer(y, nav, window_active);
        if is_lyrics && just_started {
            self.pause_lyrics_follow();
        }
        // 起步后帧循环每帧都会经由 `request_animation_frame` 标脏，指针位置下一帧
        // 就会被读到；鼠标移动再标脏是重复动作（#189）。没起步（含死区内的每次移动）
        // 和起步那次仍然标脏；`last_frame` 为空说明起步后一帧还没跑过（起步事件可能
        // 落在绘制中途被吞），这里补一次。已知边界：帧循环完全停摆时（窗口最小化等）
        // 这里不会自愈，靠系统重绘恢复。
        if !already_scrolling || self.middle_drag_last_frame.is_none() {
            cx.notify();
        }
    }

    /// 距离驱动的自动滚动 dt 上限（毫秒）：渲染卡了一拍也只按这个时长推进，
    /// 不会把卡住的时间一口气滚完。
    const MAX_DRAG_FRAME_DT_MS: f32 = 50.0;

    /// 帧循环推进一次中键自动滚动（#182）。
    ///
    /// 由 `Root::render` 在 `is_scrolling()` 时每帧调用：按当前指针离参照点的
    /// 距离算速度，乘上距上一帧的 dt，积分出这一帧的目标位置并写回。
    /// 指针停住不动时没有鼠标事件，滚动全靠这里。松手、切页、失焦后
    /// `middle_drag` 已被清掉，直接收摊，下一帧循环自然停。
    pub(crate) fn advance_middle_drag_scroll(&mut self, window: &mut gpui::Window) {
        let Some(target) = self.middle_drag.target() else {
            self.middle_drag_last_frame = None;
            return;
        };
        let nav = self.nav;
        let window_active = window.is_window_active();
        let max_top = self.drag_max_top(target);
        let now = std::time::Instant::now();
        let dt_ms = self
            .middle_drag_last_frame
            .map_or(0.0, |last| (now - last).as_secs_f32() * 1000.0)
            .min(Self::MAX_DRAG_FRAME_DT_MS);
        self.middle_drag_last_frame = Some(now);
        let Some(top) = self.middle_drag.advance(dt_ms, max_top, nav, window_active) else {
            self.middle_drag_last_frame = None;
            return;
        };
        // 歌词页：拖动期间每帧续一次让位。指针停住不动时没有鼠标事件来续，
        // 不在这里续的话跟唱 5 秒一到就会把视图拽回当前句。
        if target == DragTarget::Lyrics {
            self.pause_lyrics_follow();
        }
        self.apply_drag_top(target, top);
    }

    /// 统一页面切换：保留返回栈，详情页使用通用返回组件。
    pub(crate) fn set_nav(&mut self, nav: Nav, cx: &mut Context<Self>) {
        if self.nav == nav {
            return;
        }
        self.nav_history.push(self.nav);
        if self.nav_history.len() > 50 {
            self.nav_history.remove(0);
        }
        self.nav = nav;
        self.on_nav_changed(cx);
        cx.notify();
    }

    /// 后台刷新缓存统计（同步扫盘不能进渲染路径：设置页每次重绘都扫
    /// 目录会把 UI 卡出顿挫，预取/心跳的高频 notify 会放大这个问题）。
    pub(crate) fn refresh_cache_stats(&mut self, cx: &mut Context<Self>) {
        self.cache_summary_request_seq = self.cache_summary_request_seq.wrapping_add(1);
        let seq = self.cache_summary_request_seq;
        let work = cx.background_spawn(async { sodam_core::audio::cache_stats() });
        cx.spawn(async move |this, cx| {
            let stats = work.await;
            let _ = this.update(cx, |root, cx| {
                // 旧扫描晚到不能把新数字盖回旧值（#248）。只有最新那次落回并接着刷预估。
                if root.cache_summary_request_seq == seq {
                    root.cache_summary = stats;
                    root.refresh_upgrade_estimate(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn upgrade_account(&self) -> (Option<bool>, Option<String>) {
        (
            self.account.as_ref().map(|account| account.vip),
            self.account.as_ref().map(|account| account.user_id.clone()),
        )
    }

    fn upgrade_scope(&self) -> Option<String> {
        let (is_vip, account_user_id) = self.upgrade_account();
        sodam_core::cache::unknown_probe_scope(account_user_id.as_deref(), is_vip)
    }

    /// 刷新缓存批量升级预估信息（后台扫盘，不阻塞 UI）。
    pub(crate) fn refresh_upgrade_estimate(&mut self, cx: &mut Context<Self>) {
        self.batch_upgrade_estimate_request_seq =
            self.batch_upgrade_estimate_request_seq.wrapping_add(1);
        let seq = self.batch_upgrade_estimate_request_seq;
        let target_intent = self.batch_upgrade_target.clone();
        let (is_vip, _) = self.upgrade_account();
        let scope = self.upgrade_scope();
        let target_rank = match sodam_core::quality::target_rank(&target_intent, is_vip) {
            Some(rank) => rank,
            None => {
                self.batch_upgrade_estimate = None;
                cx.notify();
                return;
            }
        };
        let work = cx.background_spawn(async move {
            let dir = sodam_core::audio::cache_dir();
            let records = sodam_core::cache::list_cached_audio(&dir);
            sodam_core::cache::estimate_upgrade(&records, target_rank, scope.as_deref())
        });
        cx.spawn(async move |this, cx| {
            let estimate = work.await;
            let _ = this.update(cx, |root, cx| {
                if estimate_result_is_current(
                    &root.batch_upgrade_target,
                    root.batch_upgrade_estimate_request_seq,
                    &target_intent,
                    seq,
                ) {
                    root.batch_upgrade_estimate = Some(estimate);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 切换批量升级的目标档位，并重新计算预估。
    pub(crate) fn set_batch_upgrade_target(
        &mut self,
        intent: sodam_core::quality::QualityIntent,
        cx: &mut Context<Self>,
    ) {
        self.batch_upgrade_target = intent;
        self.refresh_upgrade_estimate(cx);
        cx.notify();
    }

    /// 跑一首：建会话 → 调升级 → 直接取升级路径给的「换没换文件」判定结果。
    ///
    /// 单首升级和批量升级共用这一段，改一处两边同时生效。同步函数：调用方自己
    /// 决定放进哪个后台任务；这里只碰磁盘和网络，不碰 `Root`。
    ///
    /// `levels` 决定逐首日志：单首默认日志要看得见，升级成功、「没换成更好整曲」和
    /// 「升级结果未知」记 INFO、失败记 WARN；批量几百首逐首记会刷屏，只留开跑和收尾两行汇总，
    /// 所以这几种逐首日志都降到 DEBUG。
    fn upgrade_one_cached_track(
        settings: Settings,
        track: TrackItem,
        target_intent: sodam_core::quality::QualityIntent,
        account_is_vip: Option<bool>,
        account_user_id: Option<String>,
        levels: UpgradeLogLevels,
    ) -> Outcome {
        let session = Session::new(settings);
        match session.upgrade_cached_track(
            &track,
            Some(&target_intent),
            account_is_vip,
            account_user_id.as_deref(),
        ) {
            Ok(run) => {
                // 换没换文件由升级那条路自己判定；日志和对外结论都只认 not_improved_reason。
                let outcome = Outcome::from_not_improved_reason(run.not_improved_reason);
                let (event, fields) = cache_upgrade_log_parts(
                    track.id.as_str(),
                    run.track.quality.as_str(),
                    run.not_improved_reason,
                );
                log_outlet::log_event(levels.success, LogTopic::Player, event, &fields);
                outcome
            }
            Err(failure) => {
                // 级别由调用方定：单首失败要用 WARN 进默认日志；批量几百首逐首记会刷屏，
                // 用 DEBUG 只在详细模式留痕，默认日志只看收尾汇总。
                log_outlet::log_event(
                    levels.failure,
                    LogTopic::Player,
                    "cache_upgrade_failed",
                    &[
                        ("track_id", track.id.as_str()),
                        ("detail", failure.detail.as_str()),
                    ],
                );
                Outcome::Failed
            }
        }
    }

    /// 触发单首曲目的后台缓存升级（命中缓存但档位低于当前所选时）。
    pub(crate) fn spawn_background_cache_upgrade(
        &mut self,
        track: TrackItem,
        intent: sodam_core::quality::QualityIntent,
        account_is_vip: Option<bool>,
        account_user_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let max_inflight = prefetch_concurrency().max(1);
        let key = format!("{}:{}", track.id, intent.as_setting());

        // N2 并发上限保护（复用 prefetch_concurrency，避免连续切歌并发冲垮签名服务）。
        // 数的是**在跑的任务**，不是「哪几首」：同一首在换号或清缓存之后会重新发起，
        // 按 key 记的话两次发起会共用一个槽位，上限就守不住了。
        if self.cache_upgrade_running >= max_inflight {
            return;
        }
        // 本次会话已试过升级该曲目到此档位，避免反复重试
        if !self.cache_upgrade_attempted.begin(key) {
            return;
        }

        self.cache_upgrade_running += 1;

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            Self::upgrade_one_cached_track(
                settings,
                track,
                intent,
                account_is_vip,
                account_user_id,
                UpgradeLogLevels {
                    success: LogLevel::Info,
                    failure: LogLevel::Warn,
                },
            )
        });
        cx.spawn(async move |this, cx| {
            // 单首这条路不按结果改去重记号：记号留着，档位结论由 sidecar 与下次命中判定。
            let outcome = work.await;
            let _ = this.update(cx, |root, cx| {
                root.cache_upgrade_running = root.cache_upgrade_running.saturating_sub(1);
                // 单首升级跑完了，盘上文件或记录可能变了，设置页正开着就不能还拿打开那一刻的数字说话（#248）。
                // `Upgraded` 一定换了文件；`NoHigherTier` 与 `UnknownRank` 可能只写了 sidecar 记录。
                // 统计也一起刷：字节数可能变，同一屏不能一新一旧。
                // `Failed` 不动正式缓存；批量跑着时卡片显示的是进度，收尾那条路自己会重算，这里不白扫一遍。
                if outcome != Outcome::Failed && root.nav == Nav::Settings && !root.batch_upgrading
                {
                    root.refresh_cache_stats(cx);
                }
            });
        })
        .detach();
    }

    /// 执行已有缓存的批量升级任务。
    ///
    /// 循环只跟单首共用「跑一首」；循环本身、状态和文案留在应用层。
    pub(crate) fn start_batch_upgrade(&mut self, cx: &mut Context<Self>) {
        if self.batch_upgrading {
            return;
        }
        // 正在清缓存或收缩缓存时不开跑：扫完盘到真跑之间那几首会被删掉，剩下的一首首都以
        // 「文件已被删」失败。和 `clear_cache` / 缓存维护那两道拦的是同一件事。
        if self.cache_clearing || self.cache_maintenance_running {
            let message = self.tr("正在整理缓存，请稍后再试");
            self.notify_warning_once("batch-upgrade-cache-busy", message);
            cx.notify();
            return;
        }
        // 正在退出登录：每首之前都会按 `LoggingOut` 停住，扫了也是白扫一遍全盘。
        if self.logout_in_flight {
            let message = self.tr("正在退出登录，请稍后再试");
            self.notify_warning_once("batch-upgrade-blocked", message);
            cx.notify();
            return;
        }

        let target_intent = self.batch_upgrade_target.clone();
        let (is_vip, start_user_id) = self.upgrade_account();

        // P2 权益预检：需要会员的档位只在账号确认有权益时才放行（认不出权益也算不行）。
        if sodam_core::quality::batch_upgrade_needs_confirmed_entitlement(&target_intent, is_vip) {
            let label =
                crate::ui::player_bar::quality_label(target_intent.as_setting(), self.language);
            let warn = self.localized("「{}」音质需 VIP 会员权限", std::slice::from_ref(&label));
            self.notify_warning_once("batch-upgrade-vip", warn);
            cx.notify();
            return;
        }

        self.batch_upgrading = true;
        self.batch_upgrade_cancel = false;
        self.batch_upgrade_progress = BatchUpgradeProgress::default();
        cx.notify();

        let target_rank = match sodam_core::quality::target_rank(&target_intent, is_vip) {
            Some(rank) => rank,
            None => {
                self.batch_upgrading = false;
                cx.notify();
                return;
            }
        };

        // 点下去那一刻的身份代数：扫盘也要几百毫秒，期间登出/换号的话这一批一个都不该发。
        let start_epoch = self.auth_epoch;
        // 收尾文案要分清「真的换了号」和「同一账号的会员状态刷新」：两者都推进代数，
        // 但后者报「账号已变更」是撒谎。账号信息没加载出来时也不说换了号。
        let scan_scope = self.upgrade_scope();

        // 后台扫盘读取待升级记录（排除试听文件并遵循意图上限），不阻塞主渲染线程
        let scan_work = cx.background_spawn(async move {
            let dir = sodam_core::audio::cache_dir();
            let records = sodam_core::cache::list_cached_audio(&dir);
            records
                .into_iter()
                .filter(|r| r.is_upgradeable_to(target_rank, scan_scope.as_deref()))
                .collect::<Vec<_>>()
        });

        cx.spawn(async move |this, cx| {
            let upgradeables = scan_work.await;
            let total = upgradeables.len();

            let update_res = this.update(cx, |root, cx| {
                root.batch_upgrade_progress = BatchUpgradeProgress { done: 0, total };
                cx.notify();
            });
            if update_res.is_err() {
                return;
            }

            let total_text = total.to_string();
            log_event(
                LogLevel::Info,
                LogTopic::Player,
                "cache_upgrade_batch_started",
                &[
                    ("total", total_text.as_str()),
                    ("target", target_intent.as_setting()),
                ],
            );
            let mut tally = Tally::default();
            let mut stopped: Option<StopReason> = None;
            for record in upgradeables {
                // 每首开始前重读身份、取消标志、设置和会员状态。开场那份快照不再用——
                // 旧 Cookie 就是从这里漏出去的。
                let step = this.update(cx, |root, _cx| {
                    (
                        root.batch_upgrade_stop(start_epoch),
                        root.settings.clone(),
                        root.upgrade_account(),
                    )
                });
                let Ok((stop, mut settings, (is_vip, account_user_id))) = step else {
                    return;
                };
                if let Some(reason) = stop {
                    stopped = Some(reason);
                    break;
                }

                let track = TrackItem {
                    id: record.track_id.clone(),
                    ..Default::default()
                };
                // 这里只是为了一次性会话还原缓存文件自己的档位意图，不落盘，所以来源记为
                // Derived（程序推导），不能冒充成用户的手动选择。
                settings.set_quality_intent_with_source(
                    &sodam_core::quality::QualityIntent::parse(&record.quality_tag),
                    sodam_core::quality::QualitySource::Derived,
                );
                let target_clone = target_intent.clone();
                let outcome = cx
                    .background_spawn(async move {
                        Self::upgrade_one_cached_track(
                            settings,
                            track,
                            target_clone,
                            is_vip,
                            account_user_id,
                            UpgradeLogLevels {
                                success: LogLevel::Debug,
                                failure: LogLevel::Debug,
                            },
                        )
                    })
                    .await;
                tally.record(outcome);

                let done = tally.total();
                let update_res = this.update(cx, |root, cx| {
                    root.batch_upgrade_progress = BatchUpgradeProgress { done, total };
                    cx.notify();
                });
                if update_res.is_err() {
                    return;
                }
            }

            // 取消和换号都可能落在最后一首下载期间：那时循环已经没有「下一首」可停，这两件事
            // 照样要说出来，不能被一句「完成」盖掉。判据还是那一个 `stop_reason`，
            // 免得同一个窗口里两套口径给出两种答案。
            if stopped.is_none() {
                stopped = this
                    .update(cx, |root, _cx| root.batch_upgrade_stop(start_epoch))
                    .unwrap_or(None);
            }

            let ran_text = tally.total().to_string();
            let upgraded_text = tally.upgraded.to_string();
            let failed_text = tally.failed.to_string();
            let no_higher_text = tally.no_higher.to_string();
            let unknown_result_text = tally.unknown_result.to_string();
            let stop_text = stopped.map_or("done", |reason| reason.as_str());
            log_event(
                LogLevel::Info,
                LogTopic::Player,
                "cache_upgrade_batch_finished",
                &[
                    ("total", total_text.as_str()),
                    ("ran", ran_text.as_str()),
                    ("upgraded", upgraded_text.as_str()),
                    ("failed", failed_text.as_str()),
                    ("no_higher", no_higher_text.as_str()),
                    ("unknown_result", unknown_result_text.as_str()),
                    ("stop", stop_text),
                ],
            );

            let _ = this.update(cx, |root, cx| {
                root.batch_upgrading = false;
                root.batch_upgrade_cancel = false;
                root.batch_upgrade_progress = BatchUpgradeProgress {
                    done: tally.total(),
                    total,
                };
                root.refresh_cache_stats(cx);
                // 一首都没扫到也照样说一句：用户按过取消或换了号，状态行不能停在「正在停止…」。
                if total > 0 || stopped.is_some() {
                    let counts = [tally.total().to_string(), total.to_string()];
                    match stopped {
                        Some(StopReason::IdentityChanged) => {
                            // 会员状态刷新也会推进代数：只有真换了号才说「账号已变更」。
                            let current_user_id = root
                                .account
                                .as_ref()
                                .map(|account| account.user_id.as_str());
                            let message =
                                match identity_change(start_user_id.as_deref(), current_user_id) {
                                    IdentityChange::AccountChanged => {
                                        root.localized("账号已变更，批量已停止 ({} / {})", &counts)
                                    }
                                    IdentityChange::LoginStateChanged => root
                                        .localized("登录状态已变化，批量已停止 ({} / {})", &counts),
                                };
                            root.notify_warning_once("batch-upgrade-stopped", message);
                        }
                        Some(StopReason::LoggingOut) => {
                            let message =
                                root.localized("正在退出登录，批量已停止 ({} / {})", &counts);
                            root.notify_warning_once("batch-upgrade-stopped", message);
                        }
                        Some(StopReason::Cancelled) => {
                            root.set_status("已取消 ({} / {})", &counts);
                        }
                        None => {
                            let message = root.localized(
                                "缓存升级完成：成功升级 {} 首，{} 首失败，{} 首无更好整曲，{} 首升级结果未知",
                                &[
                                    tally.upgraded.to_string(),
                                    tally.failed.to_string(),
                                    tally.no_higher.to_string(),
                                    tally.unknown_result.to_string(),
                                ],
                            );
                            match batch_upgrade_notice(tally, message) {
                                BatchUpgradeNotice::Warning(text) => {
                                    root.notify_warning_once("batch-upgrade-complete", text);
                                }
                                BatchUpgradeNotice::Success(text) => {
                                    root.notify_success_once("batch-upgrade-complete", text);
                                }
                                BatchUpgradeNotice::Status(text) => root.set_status_text(text),
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 这一轮批量现在该不该停。判据全在 [`stop_reason`] 里，这里只负责把状态喂进去。
    fn batch_upgrade_stop(&self, start_epoch: u64) -> Option<StopReason> {
        stop_reason(StopConditions {
            start_epoch,
            current_epoch: self.auth_epoch,
            cancelled: self.batch_upgrade_cancel,
            logging_out: self.logout_in_flight,
        })
    }

    /// 取消批量升级：只停在下一首之前，正在下的那一首不打断（底层没有取消句柄）。
    pub(crate) fn cancel_batch_upgrade(&mut self, cx: &mut Context<Self>) {
        if !self.batch_upgrading || self.batch_upgrade_cancel {
            return;
        }
        self.batch_upgrade_cancel = true;
        // 正在下的那一首跑完才停：先说清在等什么，别让按钮看起来没反应。
        self.set_status_text(self.tr("正在停止批量升级…"));
        cx.notify();
    }

    /// 通用返回：同页详情优先关闭，再按真实访问历史回退。
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        // 关掉同页详情时页签没变，渲染里的 sync_context 认不出来；中键还按着
        // 就会继续滚已经不显示的列表。这里先手动停手，切页时这句是幂等的。
        self.finish_middle_drag();
        if self.nav == Nav::Search && self.search_playlist.is_some() {
            self.search_playlist = None;
            self.loading_search_playlist = false;
            cx.notify();
            return;
        }
        if self.nav == Nav::Library && self.open_playlist.is_some() {
            self.close_playlist_detail();
            cx.notify();
            return;
        }
        let fallback = if self.settings.cookie.trim().is_empty() {
            Nav::Settings
        } else {
            Nav::Home
        };
        let nav = self.nav_history.pop().unwrap_or(fallback);
        if nav == Nav::Home && self.switching_queue.is_some() {
            self.abandon_queue_switch();
        }
        self.nav = nav;
        self.on_nav_changed(cx);
        cx.notify();
    }

    /// 切换导航时的懒加载：进入「我的歌单 / 我喜欢的音乐」才拉数据。
    ///
    /// 未登录时其他页面一律进不去（登录入口在设置 → 账户）。
    pub fn on_nav_changed(&mut self, cx: &mut Context<Self>) {
        // 换页代数就记在这一处：`set_nav` 和 `go_back` 是仅有的两条换页入口，都走这里。
        // 挂在 `set_nav` 上会漏掉返回，正是 #248 那个形状；后台装载回来时靠它判断
        // 界面有没有被换走。
        self.nav_seq = self.nav_seq.wrapping_add(1);
        if self.nav != Nav::Home {
            self.carousel.leave();
        }
        // 离开设置页时 canvas 会卸载：收尾正在拖的 EQ 手势并清掉旧位置，
        // 免得回到别的页面后残留会话还挂着。
        if !matches!(self.nav, Nav::Settings) {
            self.finish_eq_drag();
            if let Ok(mut guard) = self.eq_bounds.lock() {
                *guard = None;
            }
            self.settings_select = None;
            self.settings_eq_expanded = false;
            self.settings_more_menu = None;
        }
        // 进设置页要重扫缓存统计和升级预估。`set_nav` 和 `go_back` 都走这里；
        // 只挂在 `set_nav` 上会让「从详情页返回」那条路继续显示旧数字（#248）。
        if matches!(self.nav, Nav::Settings) {
            self.refresh_cache_stats(cx);
        }
        // 状态行是全局反馈，不属于某一页：切页就收走，否则「正在搜索…」会跟着
        // 用户跑到设置页上。本页自己的加载提示在这之后写入，不受影响。
        self.status_line.clear();
        // 离开设置页时录制态不会自己结束：卡片不在树上时收不到键，但回到设置页那一行
        // 还显示着「按下新的组合键…」，用户随手按一个键就被写进配置。
        self.shortcut_capture = None;
        self.clear_shortcut_note();
        // 返回历史中的播放页也要对齐当前曲目，不能沿用离开时的歌词。
        if self.nav == Nav::Lyrics {
            self.ensure_playback_assets(cx);
        }
        if !self.settings.cookie.trim().is_empty() {
            match self.nav {
                // 已经有失败终态时不自动重发：否则「失败 → set_nav(Home) → 再发」会变成
                // 断网下的无限重试循环。此时页面显示重试入口，重试由用户显式触发（#55）。
                Nav::Home => {
                    self.ensure_discover_loaded(cx);
                    if self.scene_modes_needs_request() {
                        self.start_scene_modes_request(false, cx);
                    }
                }
                // 听歌模式只负责首屏懒加载；“加载更多”必须由用户显式点击。
                // 探索卡已经加载过时，仍要给过期的常用模式一次后台换新（#394）。
                Nav::Scenes
                    if should_auto_load_scene_page(
                        self.scene_cards.is_empty(),
                        self.loading_scene_cards,
                        self.scene_modes_state,
                    ) =>
                {
                    self.load_scenes(cx)
                }
                Nav::Scenes if self.scene_modes_needs_request() => {
                    self.start_scene_modes_request(false, cx)
                }
                Nav::Library => self.load_playlists(cx),
                Nav::Liked => {
                    // 收藏页使用独立列表状态；已加载数据也要重建到页首。
                    self.finish_middle_drag_for(DragTarget::LikedDetail);
                    self.liked_detail_list.reset(self.liked.len() + 1);
                    self.load_liked(cx);
                }
                _ => {}
            }
        }
    }

    /// 封面本地路径（渲染路径唯一入口：只查状态，不发请求）。
    pub fn cover_of(&self, url: &str) -> Option<PathBuf> {
        self.cover_store.path(url)
    }

    /// 把封面交给 CoverStore；缺图时渲染先显示占位块。
    ///
    /// 去重、队列上限、失败次数都由 store 管，这里不再维护第二份账。
    /// 返回这轮新入队数；挤掉的数留给封面消费循环取走，避免直接调用提前消费。
    pub fn ensure_covers(&mut self, urls: &[String], cx: &mut Context<Self>) -> usize {
        let queued = self.cover_store.want(urls);
        if queued > 0 {
            self.pump_covers(cx);
        }
        queued
    }

    /// 驱动请求：保持最多 `MAX_CONCURRENCY` 个下载在飞，完成一个补一个。
    pub(crate) fn pump_covers(&mut self, cx: &mut Context<Self>) {
        for url in self.cover_store.drain() {
            let settings = self.settings.clone();
            let fetch_url = url.clone();
            let task = cx.background_spawn(async move {
                let session = Session::new(settings);
                let path = session.cover_path(&fetch_url);
                let color = path.as_deref().and_then(sodam_core::color::dominant_color);
                (path, color)
            });
            cx.spawn(async move |this, cx| {
                let (path, color) = task.await;
                let _ = this.update(cx, |root, cx| {
                    if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
                        let file = path
                            .as_ref()
                            .and_then(|path| path.file_name())
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let color = color
                            .map(|rgb| format!("{rgb:?}"))
                            .unwrap_or_else(|| "none".to_string());
                        log_event(
                            LogLevel::Debug,
                            LogTopic::App,
                            "cover_resolved",
                            &[
                                ("url", url.as_str()),
                                ("file", file.as_str()),
                                ("color", color.as_str()),
                            ],
                        );
                    }
                    // 下载期间这张封面可能刚好被后台淘汰删掉：解析出了路径但文件
                    // 已经没了，按 Vanished 处理，让它退回可重排，而不是把空路径
                    // 发布出去。拿不到路径则记一次失败，两次之后才放弃。
                    let outcome = match path {
                        Some(path) if path.exists() => {
                            // 同一路径重新下好：清掉之前留下的失败缓存与 gpui
                            // asset 条目（PR #348 二轮/三轮审查）——否则那次读
                            // 错误会永久滞留，同一尺寸上再也拿不回来。
                            crate::ui::cover_cache::CoverImageCache::entity(cx)
                                .update(cx, |cache, cx| cache.invalidate_failed(&path, cx));
                            CoverOutcome::Ready { path, color }
                        }
                        Some(_) => CoverOutcome::Vanished,
                        None => CoverOutcome::Failed,
                    };
                    root.cover_store.complete(&url, outcome);
                    // 失败 / 文件已没也要重绘一次：渲染会重新请求。
                    // 两种都按 `CoverStore` 的两次上限，文件反复被删不会无限重下。
                    cx.notify();
                    // 一个下载完成就补下一个，始终有界并发
                    root.pump_covers(cx);
                });
            })
            .detach();
        }
    }

    /// 拉「我的歌单」（自己创建的 + 收藏的）。
    pub fn load_playlists(&mut self, cx: &mut Context<Self>) {
        if self.loading_library || !self.playlists.is_empty() {
            return;
        }
        if self.session.is_none() {
            self.set_status_text(self.tr("需要先登录才能读取歌单"));
            cx.notify();
            return;
        }
        let settings = self.settings.clone();
        self.library_load_failed = false;
        self.loading_library = true;
        self.set_status_text(self.tr("正在读取歌单…"));
        cx.notify();
        // 请求归属发起时的身份：外部换号后旧结果整份丢弃，不让旧账号的
        // 歌单写回缓存，也把新身份的重拉接上（#185）。
        let auth_epoch = self.auth_epoch;
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::user_playlists(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.loading_library = false;
                if root.auth_epoch != auth_epoch {
                    if root.nav == Nav::Library && !root.settings.cookie.trim().is_empty() {
                        root.load_playlists(cx);
                    }
                    return;
                }
                match result {
                    Ok(playlists) => {
                        if root.nav == Nav::Library {
                            root.set_status("共 {} 个歌单", &[playlists.len().to_string()]);
                        }
                        root.playlists = playlists;
                    }
                    Err(err) => {
                        let message = root.failure_text("读取歌单失败", &err, REMOTE_TEXT);
                        root.library_load_failed = true;
                        if root.nav == Nav::Library {
                            root.notify_error_once("library-load-failed", message);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 只拉「我喜欢的音乐」的 id 集合（列表爱心状态用，比整表轻）。
    pub fn load_liked_ids(&mut self, cx: &mut Context<Self>) {
        if self.liked_loading || self.settings.cookie.trim().is_empty() {
            return;
        }
        self.liked_loading = true;
        let settings = self.settings.clone();
        // 请求归属发起时的身份：外部换号后旧结果整份丢弃，不让旧账号的
        // ids 写进新会话（#185）。
        let auth_epoch = self.auth_epoch;
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            // 启动时网络/接口可能未就绪：最多尝试 3 次（2s / 4s 退避），
            // 否则一次瞬时失败会让整个会话的爱心状态全部落在「未收藏」。
            let mut attempt = 0;
            loop {
                match sodam_core::library::liked_track_ids(&session) {
                    Ok(ids) => return Ok(ids),
                    Err(_err) if attempt < 2 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
                    }
                    Err(err) => return Err(err),
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.liked_loading = false;
                if root.auth_epoch != auth_epoch {
                    // 旧身份的结果不要：新身份还没拉过 ids，接着拉一次。
                    if !root.settings.cookie.trim().is_empty() {
                        root.load_liked_ids(cx);
                    }
                    return;
                }
                match result {
                    Ok(ids) => {
                        root.liked_ids = Arc::new(ids);
                        root.liked_ids_failed = false;
                        cx.notify();
                    }
                    Err(_) => {
                        // 未登录/网络异常：保持空集合，不打扰用户；
                        // 但置失败标记，等账号刷新成功（网络就绪信号）后自动重试。
                        root.liked_ids_failed = true;
                    }
                }
            });
        })
        .detach();
    }

    /// 点爱心：收藏 / 取消收藏（乐观更新，失败回滚）。
    pub fn toggle_like(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let id = track.id.clone();
        let liked = !self.liked_ids.contains(&id);
        {
            let mut ids = self.liked_ids.as_ref().clone();
            if liked {
                ids.insert(id.clone());
            } else {
                ids.remove(&id);
            }
            self.liked_ids = Arc::new(ids);
        }
        // 只有完整加载后才同步本地列表；未加载时后台拉全量，避免覆盖历史收藏。
        if self.liked_loaded {
            let mut list = self.liked.as_ref().clone();
            if liked {
                if !list.iter().any(|item| item.id == id) {
                    list.insert(0, track.clone());
                }
            } else {
                list.retain(|item| item.id != id);
            }
            self.liked = Arc::new(list);
        } else {
            self.load_liked(cx);
        }
        let message = if liked {
            self.localized("已收藏：{}", std::slice::from_ref(&track.title))
        } else {
            self.localized("已取消收藏：{}", std::slice::from_ref(&track.title))
        };
        self.set_status_text(message);
        cx.notify();

        let settings = self.settings.clone();
        let work_id = id.clone();
        let rollback_track = track.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::set_track_liked(&session, &work_id, liked)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if let Err(err) = result {
                    // 回滚 ids
                    let mut ids = root.liked_ids.as_ref().clone();
                    if liked {
                        ids.remove(&id);
                    } else {
                        ids.insert(id.clone());
                    }
                    root.liked_ids = Arc::new(ids);
                    // 同步回滚本地完整列表，避免 ids 与列表互相矛盾。
                    if root.liked_loaded {
                        let mut list = root.liked.as_ref().clone();
                        if liked {
                            list.retain(|item| item.id != id);
                        } else if !list.iter().any(|item| item.id == id) {
                            list.insert(0, rollback_track);
                        }
                        root.liked = Arc::new(list);
                    }
                    let message = root.failure_text("收藏失败", &err, REMOTE_TEXT);
                    root.notify_error_once("like-toggle-failed", message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 拉「我喜欢的音乐」。
    pub fn load_liked(&mut self, cx: &mut Context<Self>) {
        self.finish_middle_drag_for(DragTarget::LikedDetail);
        self.liked_detail_list.reset(self.liked.len() + 1);
        // `liked` 可能被点爱心提前预填；是否完整加载必须单独标记。
        if self.loading_liked || self.liked_loaded {
            return;
        }
        if self.session.is_none() {
            self.set_status_text(self.tr("需要先登录才能读取收藏"));
            cx.notify();
            return;
        }
        let settings = self.settings.clone();
        self.loading_liked = true;
        self.set_status_text(self.tr("正在读取我喜欢的音乐…"));
        cx.notify();
        // 请求归属发起时的身份：外部换号后旧结果整份丢弃（#185）。
        let auth_epoch = self.auth_epoch;
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::liked_songs(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.loading_liked = false;
                if root.auth_epoch != auth_epoch {
                    // 旧身份的结果不要；新身份还没拉过完整收藏，接着拉一次。
                    if !root.settings.cookie.trim().is_empty() {
                        root.load_liked(cx);
                    }
                    return;
                }
                match result {
                    Ok(tracks) => {
                        root.liked_loaded = true;
                        // 全量列表是收藏的权威快照：同步修复全局 ids，
                        // 避免启动时 ids 拉取失败后爱心状态一直错。
                        root.liked_ids =
                            Arc::new(tracks.iter().map(|track| track.id.clone()).collect());
                        root.liked_ids_failed = false;
                        root.finish_middle_drag_for(DragTarget::LikedDetail);
                        root.liked_detail_list.reset(tracks.len() + 1);
                        root.set_status("我喜欢的音乐：{} 首", &[tracks.len().to_string()]);
                        // 只取头部封面（列表封面由「可见行」按需排队）
                        let head: Vec<String> = tracks
                            .first()
                            .map(|track| vec![track.cover.clone()])
                            .unwrap_or_default();
                        root.liked = Arc::new(tracks);
                        root.ensure_covers(&head, cx);
                    }
                    Err(err) => {
                        let message = root.failure_text("读取收藏失败", &err, REMOTE_TEXT);
                        root.notify_error_once("liked-load-failed", message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 点列表行播放：用户明确点了**这一首**。
    ///
    /// 命中不可播集合时在改队列之前返回：播放状态与当前曲目都不动，
    /// 不替他跳、也不重打网络。其余情况与 [`Self::play_from`] 相同（复制一份入队）。
    pub fn play_selected_arc(
        &mut self,
        tracks: std::sync::Arc<Vec<TrackItem>>,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(track) = tracks.get(index) else {
            return;
        };
        if self.block_explicit_play(track, cx) {
            return;
        }
        self.play_from(tracks.as_ref().clone(), index, cx);
    }

    /// 随机播放整张歌单：按原顺序入队，并把播放模式切到随机。
    ///
    /// 不洗牌队列本身：官方是「先进队再随机取下一首」，队列抽屉里仍显示
    /// 真实曲目顺序。洗牌会让「上一首 / 下一首」和抽屉里的顺序对不上。
    /// 随机播放整张歌单：按原顺序入队，随机挑一首作为起点，并把模式切到随机。
    ///
    /// 不洗牌队列本身：官方是「先进队再随机取下一首」，队列抽屉里仍能
    /// 看到真实曲目。顺序上必须先切模式再入队——`play_from` 里的
    /// `queue.replace` 会清空随机轮次，反过来的话刚生成的轮次立刻失效。
    pub fn shuffle_play_arc(
        &mut self,
        tracks: std::sync::Arc<Vec<TrackItem>>,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        self.queue.mode = sodam_core::queue::PlayMode::Shuffle;
        self.settings.play_mode = self.queue.mode;
        self.save_settings();
        let start = Queue::random_start(tracks.len());
        self.play_from(tracks.as_ref().clone(), start, cx);
        // 入队后立刻生成一轮，让抽屉马上显示真实的「接下来」。
        self.queue.prepare_shuffle_round();
        self.sync_queue_cache();
        cx.notify();
    }

    /// 把整张列表入队并从 `index` 开始播放（「播放全部」与开发入口）。
    ///
    /// 这不是点某一首：起点命中不可播集合时仍走真实装载，由失败分支按 #109 的
    /// 「自动装载第一首也换歌」处理。用户点单首请用 [`Self::play_selected_arc`]。
    pub fn play_from(&mut self, tracks: Vec<TrackItem>, index: usize, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        let title = tracks
            .get(index)
            .map(|track| track.title.clone())
            .unwrap_or_default();
        let covers: Vec<String> = tracks.iter().map(|track| track.cover.clone()).collect();
        // 用户自己挑的队列：在飞的装载到这儿一律作废，回来时不许再把队列顶掉。
        self.abandon_queue_switch();
        self.queue.replace(tracks, index);
        self.carousel.fresh_is_queue = false;
        self.carousel.detached_feed = false;
        // 换了一轮队列：上一轮的扫描游标与「整圈无候选」结论不再成立。
        self.new_playback_round();
        // 列表整体换队时清掉旧播放历史，避免抽屉把上一批队列误标成“已播放”。
        self.played_history.clear();
        // 换队时保留用户选好的播放模式：之前这里强制重置成顺序播放，
        // 导致每次点歌都丢掉「单曲循环 / 随机播放」（#12）。
        self.queue_origin = match self.nav {
            Nav::Liked => QueueOrigin::Liked,
            Nav::Library => self
                .open_playlist
                .as_ref()
                .map(|(id, _, _)| QueueOrigin::Playlist(id.clone()))
                .unwrap_or(QueueOrigin::Playlist(String::new())),
            Nav::Artist => self
                .open_artist
                .as_ref()
                .map(|detail| QueueOrigin::Artist(detail.artist.id.clone()))
                .unwrap_or(QueueOrigin::Search),
            Nav::Album => self
                .open_album
                .as_ref()
                .map(|detail| QueueOrigin::Album(detail.album.id.clone()))
                .unwrap_or(QueueOrigin::Search),
            Nav::Search => QueueOrigin::Search,
            Nav::Home => QueueOrigin::Feed,
            _ => self.queue_origin.clone(),
        };
        if self.queue_origin == QueueOrigin::Feed {
            // 从发现页显式点播推荐曲目：切到推荐队列并使用无限流的列表循环。
            self.queue.mode = PlayMode::ListLoop;
            self.recommendation = self.discover_source.clone();
            self.recommendation_error = None;
            if self.loading_more_discover {
                self.discover_page_feed_seq = Some(self.recommendation_request_seq);
                self.loading_recommendation = true;
            }
        } else if !self.queue_origin.is_feed_like() {
            self.recommendation = None;
        }
        self.set_status("已入队：{}", std::slice::from_ref(&title));
        // `queue.replace` 会清空随机轮次。随机模式下直接点歌单里某首歌时，
        // 这里要立刻补生成，否则抽屉的「接下来」是空的，要等下一次切歌才有。
        // 其他模式是空操作（`prepare_shuffle_round` 自带判断）。
        self.queue.prepare_shuffle_round();
        self.sync_queue_cache();
        self.ensure_covers(&covers, cx);
        self.start_track(true, cx);
    }

    /// 打开搜索结果里的歌单：带着已知标题，切换到歌单详情页。
    pub fn open_search_playlist(&mut self, playlist: PlaylistItem, cx: &mut Context<Self>) {
        if self.loading_search_playlist {
            return;
        }
        // 从搜索结果点进歌单详情，可拖的列表换了，旧起点作废。
        self.finish_middle_drag();
        let playlist_id = playlist.id.clone();
        self.search_playlist = Some((
            playlist_id.clone(),
            playlist.title.clone(),
            Arc::new(Vec::new()),
        ));
        self.loading_search_playlist = true;
        self.set_status("正在读取歌单「{}」…", std::slice::from_ref(&playlist.title));
        cx.notify();

        let settings = self.settings.clone();
        let work_playlist_id = playlist_id.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::playlist_tracks(&Session::new(settings), &work_playlist_id)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.loading_search_playlist = false;
                match result {
                    Ok(tracks) => {
                        let count = tracks.len();
                        root.finish_middle_drag_for(DragTarget::SearchPlaylistDetail);
                        root.search_playlist_detail_list.reset(count + 1);
                        let head: Vec<String> = tracks
                            .first()
                            .map(|track| vec![track.cover.clone()])
                            .unwrap_or_default();
                        root.search_playlist =
                            Some((playlist_id, playlist.title, Arc::new(tracks)));
                        root.ensure_covers(&head, cx);
                        root.set_status("搜索歌单共 {} 首", &[count.to_string()]);
                    }
                    Err(err) => {
                        root.search_playlist = None;
                        let message = root.failure_text("读取搜索歌单失败", &err, REMOTE_TEXT);
                        root.notify_error_once("search-playlist-load-failed", message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 单曲右键「下一首播放」：插到当前曲目后面，不打断当前歌。
    pub fn play_track_next(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let title = track.title.clone();
        let cover = track.cover.clone();
        let was_empty = self.queue.insert_next(vec![track]);
        self.track_menu = None;
        self.set_status("下一首将播放：{}", std::slice::from_ref(&title));
        self.sync_queue_cache();
        self.ensure_covers(std::slice::from_ref(&cover), cx);
        if was_empty {
            self.start_track(true, cx);
        } else {
            self.spawn_prefetch(cx);
        }
        cx.notify();
    }

    /// 打开歌单：拉取曲目并展示（标题来自列表，曲目来自接口）。
    pub fn open_playlist(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        if self.loading_playlist_detail {
            return;
        }
        // 从歌单网格点进详情，可拖的列表换了，旧起点作废。
        self.finish_middle_drag();
        let playlist_title = self
            .playlists
            .iter()
            .find(|playlist| playlist.id == playlist_id)
            .map(|playlist| playlist.title.clone())
            .unwrap_or_else(|| self.tr("歌单").to_string());

        // 立刻切到详情页（曲目先空着），页面内显示 loading ——
        // 不然大歌单要等好几秒才「进得去」。
        self.open_playlist = Some((
            playlist_id.clone(),
            playlist_title.clone(),
            Arc::new(Vec::new()),
        ));
        self.finish_middle_drag_for(DragTarget::LibraryDetail);
        self.library_detail_list.reset(1);
        // 详情页的加载态只归这一次请求：退出详情页或再开一张歌单，这次就作废了。
        self.playlist_detail_seq = self.playlist_detail_seq.wrapping_add(1);
        let detail_seq = self.playlist_detail_seq;
        self.loading_playlist_detail = true;
        self.set_status_text(self.tr("正在读取歌单曲目…"));
        cx.notify();

        let settings = self.settings.clone();
        let work_id = playlist_id.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::playlist_tracks(&session, &work_id)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                // 这一份已经不归自己（退出了详情页，或又开了别的歌单）：加载态和页面
                // 都别动，动了顶掉的正是人此刻在等的那一份。
                if root.playlist_detail_seq != detail_seq {
                    return;
                }
                root.loading_playlist_detail = false;
                match result {
                    Ok(tracks) => {
                        // 系统歌单「Ta喜欢的音乐」在部分账号上普通详情接口会返回空；
                        // 已有 liked 全量数据时直接兜底，避免详情页空白。
                        let tracks = if tracks.is_empty()
                            && playlist_title.contains("喜欢")
                            && !root.liked.is_empty()
                        {
                            root.liked.as_ref().clone()
                        } else {
                            tracks
                        };
                        root.set_status("歌单共 {} 首", &[tracks.len().to_string()]);
                        let actual = tracks.len() as i64;
                        // 接口给的 track_count 可能是过期值（实测 361 vs 实际 414），
                        // 以实际拉到的曲目数为准回写网格。
                        for playlist in root.playlists.iter_mut() {
                            if playlist.id == playlist_id {
                                playlist.track_count = actual;
                            }
                        }
                        let final_count = tracks.len();
                        root.open_playlist = Some((playlist_id, playlist_title, Arc::new(tracks)));
                        root.finish_middle_drag_for(DragTarget::LibraryDetail);
                        root.library_detail_list.reset(final_count + 1);
                    }
                    Err(err) => {
                        let message = root.failure_text("读取歌单失败", &err, REMOTE_TEXT);
                        root.notify_error_once("playlist-detail-load-failed", message);
                        root.open_playlist = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 连败封顶落闸：把声音真的停下。
    ///
    /// 只写 `playing = false` 拦不住任何事——引擎照旧出声，播完照旧翻下一首，
    /// 于是「连续 3 首没播出来，已暂停」成了谎话（真机踩到）。
    pub(crate) fn halt_playback(&mut self) {
        let engine = &self.engine;
        halt_playback_with(&mut self.playback_halted, &mut self.playing, || {
            engine.pause()
        });
    }

    /// 扫一圈都没有可播候选：落闸，并把本轮结论留在常驻错误位。
    ///
    /// 条件解除（账号 / 会员状态变化让集合作废、或队列换新）后由心跳自动撤下。
    pub(crate) fn halt_exhausted_round(&mut self) {
        let message = self.tr("这一轮没有能播的歌了").to_string();
        self.round_exhausted = Some(message.clone());
        self.playback_error = Some(message.clone());
        self.notify_error_once("round-exhausted", message);
        self.halt_playback();
    }

    /// 撤下「这一轮没有能播的歌了」。
    ///
    /// 只在常驻位还挂着这句时才清空：期间它可能已被别的错误占用，不能顺手抹掉。
    pub(crate) fn clear_round_exhaustion(&mut self) {
        if let Some(message) = self.round_exhausted.take() {
            if self.playback_error.as_deref() == Some(message.as_str()) {
                self.playback_error = None;
            }
        }
    }

    /// 换队列或成功装载：上一轮的扫描游标与「整圈无候选」判定都作废。
    fn new_playback_round(&mut self) {
        self.unplayable.reset_scan();
        self.clear_round_exhaustion();
    }

    /// 当前位置之后是否还有可播候选（不含当前曲目）。
    fn has_playable_ahead(&self) -> bool {
        let unplayable = &self.unplayable;
        self.queue
            .next_playable(|id| unplayable.is_unavailable(id))
            .is_some()
    }

    /// 自动续播（曲目播完）：按不可播集合选下一个候选，不再为已知不可播的曲目打网络。
    ///
    /// 与 [`Self::next_track`] 分开，是因为手动「下一首」是用户显式动作，
    /// 单曲循环下的「播完重播」也仍走 [`Self::next_track`] 的既有语义。
    pub(crate) fn auto_advance_track(&mut self, cx: &mut Context<Self>) {
        self.drop_progress_preview();
        let has_candidate = {
            let unplayable = &self.unplayable;
            self.queue
                .advance_playable(|id| unplayable.is_unavailable(id))
                .is_some()
        };
        if !has_candidate {
            // 扫一圈只剩当前这首：它没被确认不可播就接着放——列表循环绕回自己，
            // 随机播放视为新一轮只剩这一首。只有当前这首也不可用时，
            // 「这一轮没有能播的歌了」才是真话。
            let current_playable = self
                .queue
                .current()
                .is_some_and(|track| !self.unplayable.is_unavailable(&track.id));
            if current_playable {
                self.sync_queue_cache();
                self.start_track(false, cx);
                return;
            }
            self.halt_exhausted_round();
            cx.notify();
            return;
        }
        self.sync_queue_cache();
        self.start_track(false, cx);
    }

    /// 用户明确要求继续播放：熔断回到半开，连败重新数。
    ///
    /// 只在「本来落着闸」时复位，自动跳歌那条路（还没到封顶阈值）不会路过这里，
    /// 否则每跳一首都把连败清零，封顶永远够不着。
    pub(crate) fn release_playback_halt(&mut self) {
        if self.playback_halted {
            self.playback_halted = false;
            self.consecutive_failures = 0;
        }
    }

    /// 播放 / 暂停：引擎没装载当前曲目时先装载，否则只切换播放状态。
    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.switching_queue.is_some() || self.pending_track.is_some() {
            return;
        }
        let snapshot = self.engine.snapshot();
        let needs_load = snapshot.track_id.is_empty()
            || !snapshot.error.is_empty()
            || snapshot.finished
            || self
                .queue
                .current()
                .is_some_and(|track| track.id != snapshot.track_id);
        if needs_load {
            if self.queue.is_empty() {
                self.release_playback_halt();
                self.consecutive_failures = 0;
                self.set_status_text(self.tr("队列是空的：先去搜索或打开一张歌单"));
                cx.notify();
                return;
            }
            // 队列里有歌但引擎还没装载 → 装载当前曲目
            let Some(track) = self.queue.current().cloned() else {
                return;
            };
            // 先拦再复位闸门：被拦下的点播没有尝试装载，不构成「用户要求重试」。
            if self.block_explicit_play(&track, cx) {
                return;
            }
            self.release_playback_halt();
            self.consecutive_failures = 0;
            self.start_track(true, cx);
            return;
        }
        self.release_playback_halt();
        // 恢复前先把暂停区间记到观察边界，避免播放上报把暂停时长算进收听。
        if !snapshot.playing {
            self.play_reporter.observe(&snapshot);
        }
        self.engine.toggle();
        self.playing = !snapshot.playing;
        self.wake_heartbeat();
        if self.playing {
            // 已装载曲目的「按播放」同样是用户主动播放：磁盘类预取挂起由它解除，
            // 与 `start_track(user_initiated = true)` 保持同一语义（票 #117）。
            log_prefetch_resume(self.prefetch_gate.note_user_playback());
            // 这一拍之后的渲染可能还读到暂停快照、不请求下一帧；让 ticker 补一次叫醒。
            self.lyrics_resume_pending = true;
        }
        let message = if self.playing {
            self.tr("播放中").to_string()
        } else {
            self.tr("已暂停").to_string()
        };
        self.set_status_text(message);
        cx.notify();
    }

    /// 用户显式点播命中不可播集合：不发起装载、不换歌，直接给按曲目类的原因。
    ///
    /// 返回 `true` 表示已拦截；调用方必须在**改队列之前**调用，播放状态才不会
    /// 指向新曲目、声音还停在旧曲目。两条边界：
    /// * 已落盘的**整曲**缓存先于结论（试听片段不算），装载它是本地读文件；
    /// * 账号 id 或会员状态变化即整份作废，作废后 `reason` 返回 `None`，
    ///   点播自然回到真实装载请求。
    fn block_explicit_play(&mut self, track: &TrackItem, cx: &mut Context<Self>) -> bool {
        let Some(reason) = self.unplayable.reason(&track.id) else {
            return false;
        };
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.has_full_track_cached(&track.id))
        {
            return false;
        }
        if log_outlet::enabled(LogLevel::Info, LogTopic::Player) {
            log_event(
                LogLevel::Info,
                LogTopic::Player,
                "explicit_unplayable",
                &[("track_id", track.id.as_str()), ("reason", reason.as_str())],
            );
        }
        let message = self.tr(per_track_reason_text(reason)).to_string();
        // 一次性反馈：状态行 + 轻提示，不占用常驻错误位。
        self.notify_warning_once("track-unavailable-explicit", message);
        cx.notify();
        true
    }

    /// 装载并播放「当前队列曲目」：后台下载+解密 → 回 UI 线程交给引擎。
    ///
    /// `user_initiated` 只用于预取管线的恢复信号：磁盘类挂起等的是「下一次用户
    /// 主动播放」，自动续播 / 自动跳过不算——它们可能正被同一个故障卡着。
    pub fn start_track(&mut self, user_initiated: bool, cx: &mut Context<Self>) {
        let Some(track) = self.queue.current().cloned() else {
            self.set_status_text(self.tr("队列是空的：先去搜索或打开一张歌单"));
            cx.notify();
            return;
        };
        // 走到这里就是一次被明确要求（或被允许）的播放尝试：闸门若开着，说明是用户
        // 按了播放/切歌，熔断回半开。自动续播路径在巡检处已被闸门拦住。
        self.release_playback_halt();
        // 恢复信号按故障类分：磁盘类以下一次用户主动播放为事件（票 #112）。
        // 自动续播 / 自动跳过不解除：它们可能正被同一个故障卡着。
        if user_initiated {
            log_prefetch_resume(self.prefetch_gate.note_user_playback());
        }
        self.playing = true;
        self.play_seq = self.play_seq.wrapping_add(1);
        let request_seq = self.play_seq;
        self.pending_preload = None;
        self.pending_track = Some(track.clone());
        self.pending_engine_load = None;
        self.drop_progress_preview();
        self.wake_heartbeat();
        self.set_status("正在准备播放：{}…", std::slice::from_ref(&track.title));
        // 每次切歌都只留新曲目的原图需求；不在歌词页时也要清掉上一轮的排队和补排。
        self.cover_store.retain_original_only(&track.cover);
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        self.start_track_lyrics(&track, cx);
        cx.notify();

        let settings = self.settings.clone();
        let account_is_vip = self.account.as_ref().map(|a| a.vip);
        // 这次尝试属于哪一份登录身份：回来时若已经换过，结论不成立。
        let auth_epoch = self.auth_epoch;
        // 这次尝试用的是哪台签名服务（PR #348 四审 L4460）：按**请求发起时的
        // 签名身份**判定，而不是只看纪元——面板改完设置、保存回调还没推进纪元
        // 的那段窗口里，失败其实来自新服务，按纪元会把它当过期结论丢掉，
        // 用户看到「已切换签名服务，点播放重试」但其实什么都没换成。
        let request_signer = (settings.signer_url.clone(), settings.signer_token.clone());
        let work_track = track.clone();
        // 单层预算：还要不要再来一次由**这次失败的分类**决定。
        // 之前是无条件 3 次线性退避，于是「这首已下架」「签名服务要求鉴权」这类
        // 永远不会因为重试变好的失败也要打满三次——既拖慢恢复，又白踩共享服务。
        // 单次尝试内部的「卡住」由 libresoda 的空闲读超时（20s）负责；这里刻意不设
        // 总墙钟上限，否则等于把刚拆掉的「整首下载总时限」从另一侧装回来。
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            let was_cached = session.is_cached(&work_track.id);
            // 轨迹写在后台线程：开始 / 每次失败判定 / 最终成功或放弃各一行。
            // 永久失败只留一次尝试的记录，不会因为预算再打一次远程。
            let trace = PlaybackTrace::global(&work_track.id);
            let result = drive_play_attempt(
                PlayBudget::default(),
                trace.as_ref(),
                std::time::Instant::now(),
                |_| session.download_to_cache(&work_track, account_is_vip),
                std::thread::sleep,
            );
            (result, was_cached)
        });
        cx.spawn(async move |this, cx| {
            let (result, was_cached) = work.await;
            let _ = this.update(cx, |root, cx| {
                // 这次加载已经被更新的播放请求取代 → 整个结果作废
                if root.play_seq != request_seq {
                    if log_outlet::enabled(LogLevel::Debug, LogTopic::Player) {
                        let seq = request_seq.to_string();
                        let current = root.play_seq.to_string();
                        log_event(
                            LogLevel::Debug,
                            LogTopic::Player,
                            "load_stale",
                            &[
                                ("seq", seq.as_str()),
                                ("current", current.as_str()),
                                ("track_id", track.id.as_str()),
                            ],
                        );
                    }
                    return;
                }
                match result {
                    Ok(cached) => {
                        let actual_rank = cached.quality_rank;
                        let actual_quality = cached.quality.clone();
                        let intent = root.settings.quality_intent();
                        let (is_vip, account_user_id) = root.upgrade_account();
                        let scope = root.upgrade_scope();
                        let needs_upgrade = was_cached
                            && cached.needs_auto_upgrade(&intent, is_vip, scope.as_deref());
                        let sequence = root.engine.load(track.clone(), cached);
                        root.pending_engine_load = Some(sequence);
                        root.progress_token = Some(sequence);
                        root.playback_error = None;
                        // 成功装载：上一轮「扫一圈」的游标作废。
                        root.new_playback_round();
                        // 记录真实播放历史（去重最近一条，避免重复刷屏）
                        if root.played_history.last().map(String::as_str) != Some(track.id.as_str())
                        {
                            root.played_history.push(track.id.clone());
                            let overflow = root.played_history.len().saturating_sub(100);
                            if overflow > 0 {
                                root.played_history.drain(0..overflow);
                            }
                        }
                        // 命中缓存但档位低于目标，且没有探测过该目标档位时，后台升级。
                        if needs_upgrade {
                            root.spawn_background_cache_upgrade(
                                track.clone(),
                                intent.clone(),
                                is_vip,
                                account_user_id,
                                cx,
                            );
                        }
                        // 与所选不符：低于和高于都用同一句格式说出两侧，不猜原因——
                        // 低于是「没有权益」与「这首没有该档位」返回值相同；高于是候选集里
                        // 没有等于或低于上限的流，服务端退回全量取最优（#82），但据此说
                        // 「这首只有更高档」是过头的：实测回退的全是试听片段。
                        // 通道走状态行，#94 之后它有渲染出口，这类事实不该打断用户。
                        let mismatch =
                            sodam_core::quality::visible_tier_mismatch(&intent, actual_rank);
                        let selected_name = crate::ui::player_bar::quality_label(
                            intent.as_setting(),
                            root.language,
                        );
                        let actual_name =
                            crate::ui::player_bar::localized_quality(actual_quality, root.language);
                        let both = [selected_name, actual_name];
                        // 三条文案都写状态行。不符的两句模板放在核心层（`TierMismatch::notice_key`），
                        // 与档位菜单共用同一条叫法；「播放中」这条字面量留在 `.set_status(` 后面，
                        // 好让 i18n 守卫 `every_static_ui_key_has_an_english_entry` 扫到。
                        match mismatch {
                            Some(direction) => {
                                root.set_status(direction.notice_key(), &both);
                            }
                            None => {
                                root.set_status("播放中：{}", std::slice::from_ref(&track.title));
                            }
                        }
                        // 开播后立刻预取下一首，切歌时基本是秒开
                        root.spawn_prefetch(cx);
                    }
                    Err(failure) => {
                        // 技术原文只进日志漏斗（阶段 + 已切断查询串的原始错误）；
                        // 界面上只留下面那一句人话。
                        let context = load_failure_context(failure.stage, root.language);
                        root.log_failure(&context, &failure);
                        let engine_playing = root.engine.snapshot().playing;
                        let identity_current = clear_attempt_and_check_identity(
                            &mut root.pending_track,
                            &mut root.progress_token,
                            &mut root.playing,
                            engine_playing,
                            root.auth_epoch == auth_epoch,
                        );
                        // 尝试跨过一次登录 / 账号身份变更：结论属于旧身份，别用它
                        // 落闸、挂预取、写不可播集合，也别替用户跳歌。
                        // 旧签名服务出发的失败（PR #348 二/三/四审）：用户已经换走，
                        // 这次失败不能落闸、挂预取、写签名错误。**不恢复 pending_track**
                        // ——它已随失败清掉、也没有引擎装载在途，放回去会让 heartbeat
                        // 清不掉、toggle_play 见到 pending_track 就空转。
                        // 队列选中项保持不变，用户点播放即用新服务重新装载。
                        let signer_stale = root.settings.signer_url != request_signer.0
                            || root.settings.signer_token != request_signer.1;
                        if identity_current && signer_stale {
                            root.set_status_text(
                                root.tr("已切换签名服务；点播放即可用新服务装载这首歌"),
                            );
                            return;
                        }
                        root.handle_play_failure(
                            identity_current,
                            PlayIntent::Now,
                            &failure,
                            &track,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn handle_play_failure(
        &mut self,
        identity_current: bool,
        intent: PlayIntent,
        failure: &PlaybackFailure,
        track: &TrackItem,
        cx: &mut Context<Self>,
    ) {
        if !identity_current {
            return;
        }
        let recorded_at = std::time::Instant::now();
        let previous_failures = self.consecutive_failures;
        let mut decision = decide_play_failure(PlayFailureInput {
            intent,
            failure,
            has_candidate: has_playable_after_failure(
                &self.queue,
                &self.unplayable,
                &track.id,
                failure,
                recorded_at,
            ),
            consecutive_failures: previous_failures,
            mode: self.queue.mode,
        });
        self.suspend_prefetch(failure);

        match decision.record {
            FailureRecord::None => {}
            FailureRecord::Unplayable => {
                self.unplayable
                    .record_failure_at(&track.id, failure, recorded_at);
            }
        }
        if counts_consecutive_failure(intent, failure) {
            self.consecutive_failures += 1;
        }

        let mut advanced = false;
        if decision.advance == Advance::Stay && decision.halt == Halt::ExhaustedRound {
            // 整圈只清理失效 redo，不移动队列。
            let unplayable = &self.unplayable;
            self.queue
                .discard_unavailable_redo(|id| unplayable.is_unavailable(id));
        }
        if decision.advance == Advance::Next {
            advanced = advance_failure_queue(&mut self.queue, &self.unplayable);
            if !advanced {
                decision = decide_play_failure(PlayFailureInput {
                    intent,
                    failure,
                    has_candidate: false,
                    consecutive_failures: previous_failures,
                    mode: self.queue.mode,
                });
            }
        }
        let notice_key = match decision.halt {
            Halt::ExhaustedRound => "round-exhausted",
            _ if decision.record == FailureRecord::Unplayable => "track-unavailable",
            _ => "track-stream-failed",
        };
        let skipped = skipped_after_advance(decision, advanced);

        let message = if decision.halt == Halt::ExhaustedRound {
            self.tr("这一轮没有能播的歌了").to_string()
        } else {
            self.tr(play_failure_text(failure, skipped)).to_string()
        };
        match decision.notice.slot {
            NoticeSlot::None => {
                if decision.halt == Halt::None {
                    self.playback_error = None;
                    if decision.record == FailureRecord::Unplayable {
                        self.clear_round_exhaustion();
                    }
                }
            }
            NoticeSlot::PlaybackError => self.playback_error = Some(message.clone()),
            NoticeSlot::RoundExhausted => {
                self.round_exhausted = Some(message.clone());
                self.playback_error = Some(message.clone());
            }
        }
        match decision.notice.channel {
            NoticeChannel::None => {}
            NoticeChannel::Warning => {
                self.notify_warning_once(notice_key, message.clone());
            }
            NoticeChannel::Error => {
                self.notify_error_once(notice_key, message.clone());
            }
            NoticeChannel::WarningThenError => {
                self.notify_warning_once(notice_key, message.clone());
            }
        }

        match decision.halt {
            Halt::None => {}
            Halt::ExhaustedRound | Halt::Playback => self.halt_playback(),
            Halt::ConsecutiveFailures => {
                self.halt_playback();
                let halted = self.tr("连续 3 首没播出来，已暂停").to_string();
                self.playback_error = Some(halted.clone());
                self.notify_error_once("consecutive-stream-failures", halted);
            }
        }

        match decision.advance {
            Advance::Stay => {}
            Advance::RetrySame => self.advance_next(false, cx),
            Advance::Next => {
                self.drop_progress_preview();
                self.sync_queue_cache();
                self.start_track(false, cx);
            }
        }
    }

    /// 切到下一个播放模式：列表循环 → 单曲循环 → 随机播放（对齐官方轮换顺序）。
    pub fn cycle_play_mode(&mut self, cx: &mut Context<Self>) {
        self.queue.mode = self.queue.mode.next();
        // 换模式后重算随机顺序，避免沿用上一个模式留下的待播队列。
        self.queue.reset_shuffle_round();
        // 切到随机时立刻按当前歌单生成一整轮，否则面板要等下一次切歌才有内容，
        // 看起来像是「只有当前这首在随机」。
        self.queue.prepare_shuffle_round();
        self.settings.play_mode = self.queue.mode;
        let label = self.tr(self.queue.mode.label());
        self.set_status("播放模式：{}", &[label.to_string()]);
        self.save_settings();
        cx.notify();
    }

    /// 用户点了下一首（按钮 / 快捷键 / 媒体键）：算主动播放，自动路径见 [`Self::advance_next`]。
    pub fn next_track(&mut self, cx: &mut Context<Self>) {
        if self.switching_queue.is_none() {
            self.advance_next(true, cx);
        }
    }

    /// 推进到下一首。`user_initiated` 区分用户按钮与自动路径（播完重播、
    /// 单曲循环原地重试）：只有前者算预取管线磁盘类挂起的恢复事件。
    fn advance_next(&mut self, user_initiated: bool, cx: &mut Context<Self>) {
        // 切歌时丢掉进度预览，避免「拖到一半换歌」把 seek 用到新歌上。
        // 队列当前项不会被移除（remove 拒绝当前项），所以直接推进即可。
        self.drop_progress_preview();
        self.queue.advance();
        self.sync_queue_cache();
        self.start_track(user_initiated, cx);
    }

    /// 用户点了上一首：同样算主动播放。
    pub fn prev_track(&mut self, cx: &mut Context<Self>) {
        if self.switching_queue.is_some() {
            return;
        }
        self.drop_progress_preview();
        self.queue.rewind();
        self.sync_queue_cache();
        self.start_track(true, cx);
    }

    /// 发起一次配置热重载轮询（main.rs 心跳每 ~500ms 调用一次）。
    ///
    /// 返回 `None` 表示上一次轮询还在后台跑，这次跳过。
    pub(crate) fn begin_config_poll(&mut self) -> Option<super::ConfigPollRequest> {
        if self.config_poll_busy {
            return None;
        }
        self.config_poll_busy = true;
        Some(super::ConfigPollRequest {
            tracker: self.config_reload.clone(),
            path: Settings::config_path(),
            current: self.settings.clone(),
            cookie_fill: if self.env_cookie_opted_out {
                EnvCookieFill::Skip
            } else {
                EnvCookieFill::Allow
            },
        })
    }

    /// 收轮询结果并应用（UI 线程）。
    ///
    /// `snapshot` 是发起轮询时的设置快照：若本地在这段往返时间里又改过，
    /// 就不拿旧快照之后的外部结果整份覆盖新值（#185 审计）——丢弃本次应用且
    /// 不确认指纹，下一轮轮询会拿新快照重新比较，外部改动不会被吞掉。
    pub(crate) fn finish_config_poll(
        &mut self,
        event: sodam_core::config_watch::ReloadEvent,
        snapshot: Settings,
        cx: &mut Context<Self>,
    ) {
        self.config_poll_busy = false;
        match event {
            sodam_core::config_watch::ReloadEvent::Quiet
            | sodam_core::config_watch::ReloadEvent::Unchanged => {}
            sodam_core::config_watch::ReloadEvent::Apply {
                settings,
                fingerprint,
            } => {
                // 本地没动过才应用；应用了才确认这份指纹——被丢弃时留给下一轮
                // 重新处理（下一轮拿新快照比较，文件没变就 Unchanged 收尾）。
                if self.settings == snapshot {
                    // 登出记号只在「外部文件写进非空 Cookie」时解除。记号生效时
                    // 轮询传 `EnvCookieFill::Skip`，补出来的 Cookie 一定是空的；
                    // 能走到这里，且本地这份快照还是登出后的空 Cookie，说明非空
                    // Cookie 来自文件（手动粘贴/换号），不是环境变量（#192）。
                    if !settings.cookie.trim().is_empty() {
                        self.env_cookie_opted_out = false;
                    }
                    self.apply_external_settings(*settings, cx);
                    let mut tracker = self
                        .config_reload
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    tracker.acknowledge(Some(fingerprint));
                }
            }
            sodam_core::config_watch::ReloadEvent::Corrupt(error) => {
                self.log_failure("配置文件热重载解析失败", &error);
                let message = self.localized(
                    "配置文件解析失败（{}）：已保留当前设置，未改动文件",
                    &[error],
                );
                self.notify_warning_once("config-reload-corrupt", message);
                cx.notify();
            }
        }
    }

    /// 外部改动的配置热生效：只应用、不保存（#185）。
    ///
    /// 字段分三类：
    /// * 已有即时生效路径的（主题/语言/音量/播放模式/缓存上限/详细日志/快捷键/EQ）——
    ///   沿用同样的应用逻辑，只是不回写文件；
    /// * 会话类（签名地址/Token/Cookie/设备身份/音质意图）——重建会话，当前曲目
    ///   不断，下一次取流/搜索/上报用新值；Cookie 变更视为换身份；
    /// * 其余（搜索历史、titlebar 等）——随 `settings` 整体替换自然生效。
    fn apply_external_settings(&mut self, mut incoming: Settings, cx: &mut Context<Self>) {
        // 热重载的 Loaded 分支已在 try_load_from 归一；这里再归一一次，防直接调用或未来新入口传入未归一数据。
        sodam_core::eq::normalize_eq(&mut incoming.eq);
        let old = self.settings.clone();

        // 防回跳：用户正拖着音量滑条时，外部重载不动音量。
        if self.volume_drag.scrubbing() {
            // 外部改的音量和内存里保留的不一样：这份保留值收尾时要落盘，否则盘上留着
            // 外部那个值，重启会回到另一个音量。没变就不动，免得白写一次。
            if incoming.volume != old.volume
                || incoming.volume_before_mute != old.volume_before_mute
            {
                self.volume_drag.mark_unsaved();
            }
            incoming.volume = old.volume;
            incoming.volume_before_mute = old.volume_before_mute;
        }
        // 防回跳：用户正拖着 EQ 竖条时，外部重载不动当前曲线，但保留外部新增的
        // 自定义预设与 id 分配器；否则收尾落盘会把外部预设写没。
        if self.eq_drag.scrubbing() {
            if incoming.eq != old.eq {
                self.eq_drag.mark_unsaved();
            }
            let mut merged = old.eq.clone();
            merged.enabled = incoming.eq.enabled;
            merged.custom_presets = incoming.eq.custom_presets.clone();
            merged.next_custom_id = incoming.eq.next_custom_id;
            if let Some(id) = merged.preset_custom_id() {
                let still_matches = merged
                    .custom_presets
                    .iter()
                    .any(|preset| preset.id == id && preset.bands == merged.bands);
                if !still_matches {
                    merged.preset = "custom".to_string();
                }
            }
            incoming.eq = merged;
        }
        // 设备身份不轮换：外部文件没带（或带坏了）身份时，沿用当前已生成的这份。
        if !incoming.login_device().is_valid() && old.login_device().is_valid() {
            incoming.login_device_id = old.login_device_id.clone();
            incoming.login_install_id = old.login_install_id.clone();
        }
        let shortcuts_changed = crate::shortcuts::Slot::ALL.iter().any(|slot| {
            crate::shortcuts::configured_of(&old, *slot)
                != crate::shortcuts::configured_of(&incoming, *slot)
        });
        // 另算一份「音质变没变」不算第二张分类表：它只决定要不要按新意图重新预取，
        // 要不要重建会话由下面的 `session_inputs_differ` 统一判。
        let quality_changed =
            old.quality != incoming.quality || old.quality_source != incoming.quality_source;
        let session_changed = incoming.session_inputs_differ(&old);
        let cookie_changed = incoming.cookie != old.cookie;
        // 签名服务在热重载里被换（PR #348 三轮审查，diff 外 Major）：在途装载
        // 失败回来时按「请求发起时的签名身份」比对（四审 L4460），换过就只能
        // 当过期结论丢掉——这里不需要额外的纪元计数。
        // 音频输出与启动共用归一规则：非法值回退；env 覆盖只在开流时生效，不写回配置。
        sodam_core::audio_config::apply(
            &mut incoming.audio_backend,
            &mut incoming.audio_sample_rate,
        );
        self.settings = incoming.clone();
        if old.eq != incoming.eq {
            self.engine.set_eq(&incoming.eq);
        }

        // 主题：与 `set_ui_theme*` 同一套应用逻辑（认不得的值回到跟随系统），不落盘。
        if old.theme != incoming.theme {
            self.apply_theme_state(&incoming.theme, cx);
        }
        // 语言：与 `set_language` 同一套应用逻辑，但不落盘。
        if old.language != incoming.language {
            self.apply_language_state(&incoming.language, cx);
        }
        // 详细日志即时生效。
        if old.detailed_logs != incoming.detailed_logs {
            log_outlet::set_global_detailed(incoming.detailed_logs);
        }
        // 音频输出配置：外部改配置也真正切流，不只在内存里换个数字。
        if old.audio_backend != incoming.audio_backend
            || old.audio_sample_rate != incoming.audio_sample_rate
        {
            self.engine.reconfigure_audio();
        }
        // 音量与静音前音量：直接喂引擎（set_volume 内部已钳制）。
        if old.volume != incoming.volume || old.volume_before_mute != incoming.volume_before_mute {
            self.engine.set_volume(incoming.volume);
        }
        // 播放模式：队列按钮在播放栏，settings 换掉后同步给队列。
        // 切到随机要重建随机轮次：面板的「接下来」直接读 shuffle_round，
        // 不重建会显示空列表或旧模式残留的顺序。
        if old.play_mode != incoming.play_mode {
            self.queue.mode = incoming.play_mode;
            self.queue.reset_shuffle_round();
            self.queue.prepare_shuffle_round();
        }
        // 缓存上限：触一次维护，让超限的旧缓存马上被清。
        if old.audio_cache_limit_mb != incoming.audio_cache_limit_mb {
            self.maintain_cache_now(cx);
        }
        // 快捷键：置脏位，main.rs 心跳里统一重绑（清空 + 重建 keymap）。
        if shortcuts_changed {
            self.shortcuts_dirty.store(true, Ordering::Release);
        }
        // 会话类改动：重建会话（不落盘）。当前曲目不断；下一次取流/搜索/上报用新值。
        if session_changed {
            match self.session.as_mut() {
                Some(session) => session.adopt(&incoming),
                None => self.session = Some(Session::new(&incoming)),
            }
        }
        if !cookie_changed {
            self.play_reporter.apply_settings(incoming.clone());
        }
        // Cookie 变了就是换了身份：旧身份的结论全部作废，账号与「我喜欢的」按新身份刷新。
        if cookie_changed {
            if incoming.cookie.trim().is_empty() {
                self.clear_identity_state(&old.cookie, cx);
            } else {
                // 推荐请求会立即读取 played_media，必须先清掉旧身份的历史和当前播放。
                let last_load = self
                    .pending_engine_load
                    .unwrap_or_else(|| self.engine.snapshot().load_seq);
                self.play_reporter
                    .reset_while_playing(incoming.clone(), last_load);
                // 换号但保留当前播放：队列不清，可在飞的歌单 / 电台装载必须作废。
                // 不推这一格的话，旧账号的装载回来照样认领得到，把旧队列顶掉。
                self.abandon_queue_switch();
                self.invalidate_identity_conclusions();
                // A 的账号信息（昵称/VIP）不再代表当前身份：先清空，刷新成功写入
                // B 的信息；刷新失败时 VIP 状态按未知处理，不按 A 的算（#185 审计）。
                self.account = None;
                if self.nav == Nav::Settings {
                    self.refresh_upgrade_estimate(cx);
                }
                // 旧账号的歌单/收藏缓存是身份私有数据：换号不清，新账号会直接
                // 看到旧账号的列表（加载守卫会拦住重拉）。保留当前播放。
                self.playlists.clear();
                self.library_load_failed = false;
                self.liked = Arc::new(Vec::new());
                self.liked_ids = Arc::new(HashSet::new());
                self.liked_ids_failed = false;
                self.liked_loaded = false;
                self.close_playlist_detail();
                // 常用模式/探索歌单同样属于上一个账号：清掉；正停在这一页就用新身份重读，
                // 否则页面会空到用户离开再回来。
                self.reset_scene_state();
                self.preload_scene_modes(cx);
                if self.nav == Nav::Home {
                    self.ensure_discover_loaded(cx);
                }
                if self.nav == Nav::Scenes {
                    self.load_scenes(cx);
                } else if self.nav == Nav::Library {
                    self.load_playlists(cx);
                }
                self.refresh_account(cx);
                self.load_liked_ids(cx);
            }
        }
        // 音质意图变了：按新意图重新预取下一首（正在播的这首不受影响）。
        if quality_changed {
            self.spawn_prefetch(cx);
        }

        // 接受了外部改动，备份也跟上：热重载不写盘，备份不同步的话，
        // 之后主文件损坏走恢复会退回加载时的旧值（#185 审计）。IO 放后台。
        let backup_path = Settings::config_path();
        let backup_settings = self.settings.clone();
        cx.background_spawn(async move {
            let _ = sodam_core::config::write_settings_backup(&backup_path, &backup_settings);
        })
        .detach();

        // 普通反馈只走底部状态行（#203）：状态行本身是新文案顶掉旧文案，
        // 不会再叠出第二条；全局轻提示留给需要叫住用户的事件。
        self.set_status_text(self.tr("配置文件已更新，改动已生效"));
        cx.notify();
    }
}

/// SVG 字节包成 gpui 图；SVG 的解析发生在渲染时，这里只包一层。
fn contributor_image(bytes: Vec<u8>) -> Arc<gpui::Image> {
    Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::SVG, bytes))
}

/// 外部打开的两种语义，不可互换。
#[derive(Debug)]
pub(crate) enum ExternalOpen {
    /// 交给系统默认浏览器/协议处理程序的 URL。
    Url(&'static str),
    /// 交给系统默认应用的本地路径（文件或目录）；Linux 下裸路径进 `open_url` 会因 URI 解析失败而静默无操作。
    Path(PathBuf),
}

fn config_open_target() -> ExternalOpen {
    ExternalOpen::Path(Settings::config_path())
}

fn log_directory_open_target() -> ExternalOpen {
    ExternalOpen::Path(sodam_core::log_outlet::log_dir())
}

fn repository_open_target() -> ExternalOpen {
    ExternalOpen::Url(env!("CARGO_PKG_REPOSITORY"))
}

/// gpui 的入口返回 `()` 且失败只写日志，所以这里既没有错误分支，也不写状态文案。
fn apply_external_open(cx: &mut Context<Root>, target: ExternalOpen) {
    match target {
        ExternalOpen::Url(url) => cx.open_url(url),
        ExternalOpen::Path(path) => cx.open_with_system(&path),
    }
}

/// 预取逐曲冷却：非按曲目、非全局的失败在 60 秒内不再重排。
///
/// 按曲目结论由不可播集合永久拦截，全局故障由管线闸门挂起——这张冷却表两者都不收，
/// 所以它没有「永久失败」这一档，也不该用 `Retryability::Never` 当跳过判据。
///
/// 与 `PrefetchGate::COOLDOWN` 数值相同但作用域不同（逐曲 vs 整条管线），刻意各留
/// 一个常量：以后调一处时不该被动改另一处。
const PREFETCH_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

/// 冷却是否仍在生效。只按时间判定：这里没有「永久」分支（见上面的常量注释）。
fn prefetch_cooldown_active(failed_at: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(failed_at) < PREFETCH_RETRY_COOLDOWN
}

/// 记下一次逐曲冷却；超过上限时淘汰最旧的一条。
///
/// 冷却表只影响下一轮重排，淘汰最旧条目最多让某一首早一点重试，不会产生永久黑名单。
fn note_prefetch_cooldown(
    cooldown: &mut HashMap<String, std::time::Instant>,
    track_id: &str,
    now: std::time::Instant,
) {
    cooldown.insert(track_id.to_string(), now);
    if cooldown.len() <= 256 {
        return;
    }
    let oldest = cooldown
        .iter()
        .min_by_key(|(_, failed_at)| **failed_at)
        .map(|(track_id, _)| track_id.clone());
    if let Some(oldest) = oldest {
        cooldown.remove(&oldest);
    }
}

/// 预取路径对一次失败的三种处置，与 `is_per_track` / `is_global_failure` 同一判据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefetchFailureRoute {
    /// 按曲目不可播：进不可播集合，后面的歌照常排。
    PerTrack,
    /// 全局故障：挂起整条管线。
    Suspend,
    /// 其余失败：只给这一首 60 秒冷却。
    Cooldown,
}

fn prefetch_failure_route(failure: &PlaybackFailure) -> PrefetchFailureRoute {
    if failure.is_per_track() {
        PrefetchFailureRoute::PerTrack
    } else if is_global_failure(failure) {
        PrefetchFailureRoute::Suspend
    } else {
        PrefetchFailureRoute::Cooldown
    }
}

/// 预取管线挂起/恢复只在日志里留痕（对用户静默）。
///
/// 同一段故障最多每分钟一对（冷却到期后重试仍失败会再挂起一次），
/// 巡检每 5 秒路过一次不会重复刷屏。
fn log_prefetch_suspension(class: SuspensionClass) {
    log_event(
        LogLevel::Info,
        LogTopic::Prefetch,
        "suspended",
        &[("class", class.as_str())],
    );
}

/// `None` 表示这次事件没有解除任何挂起（不写日志）。
fn log_prefetch_resume(reason: Option<SuspensionClass>) {
    let Some(reason) = reason else {
        return;
    };
    log_event(
        LogLevel::Info,
        LogTopic::Prefetch,
        "resumed",
        &[("reason", reason.as_str())],
    );
}

/// 阶段名的中文原文（稳定 i18n key）。
///
/// 「地址解析（含签名）」不是笔误：上游把这两步的失败压成了同一个无相位错误，
/// 现在分不开就明说分不开，别假装报出了四个独立阶段。
fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::ResolveStream => "地址解析（含签名）",
        Stage::Transfer => "音频体传输",
        Stage::Unpack => "解密落盘",
        Stage::Input => "参数",
        Stage::Network => "网络传输",
    }
}

fn has_playable_after_failure(
    queue: &Queue,
    unplayable: &UnplayableTracks,
    track_id: &str,
    failure: &PlaybackFailure,
    recorded_at: std::time::Instant,
) -> bool {
    queue
        .next_playable(|id| {
            unplayable.is_unavailable_after_failure(track_id, id, failure, recorded_at)
        })
        .is_some()
}

fn advance_failure_queue(queue: &mut Queue, unplayable: &UnplayableTracks) -> bool {
    queue
        .advance_playable(|id| unplayable.is_unavailable(id))
        .is_some()
}

fn skipped_after_advance(decision: PlayFailureDecision, advanced: bool) -> bool {
    decision.advance == Advance::Next && advanced
}

fn clear_attempt_and_check_identity(
    pending_track: &mut Option<TrackItem>,
    progress_token: &mut Option<u64>,
    playing: &mut bool,
    engine_playing: bool,
    identity_current: bool,
) -> bool {
    *pending_track = None;
    *progress_token = None;
    if identity_current {
        return true;
    }
    *playing = engine_playing;
    false
}

/// 状态位与暂停回调同一入口，测试可确认没有只改标志位。
fn halt_playback_with(playback_halted: &mut bool, playing: &mut bool, pause: impl FnOnce()) {
    *playback_halted = true;
    *playing = false;
    pause();
}

/// 日志里的装载失败上下文。阶段名也走词典：界面是什么语言，日志就是什么语言，
/// 不必让用户（或替用户看日志的人）在英文界面里读中文阶段名。
fn load_failure_context(stage: Stage, language: Language) -> String {
    format!("播放装载失败（{}）", language.text(stage_label(stage)))
}

/// 歌词加载完成后的状态行文案（中文原文即稳定 i18n key）。
fn lyrics_status_key(kind: LyricsKind) -> &'static str {
    match kind {
        LyricsKind::Instrumental => "「{}」是纯音乐，没有歌词",
        LyricsKind::Empty => "「{}」没有可用歌词",
        LyricsKind::Lines => "「{}」歌词已加载",
    }
}

/// 一次播放尝试失败后给人看的那一句（中文原文即稳定 i18n key）。
///
/// TLS 握手失败、超时、DNS 对用户是同一件事，合并成一条——多个可能原因不该甩给用户排查
/// （Microsoft / NN/g 的成文准则）。上游技术原文一律只进 `log_failure`，不上界面。
/// 三条共用说法 `REMOTE_TEXT` / `SAVE_TEXT` / `RETRY_TEXT` 定义在 [`super`]。
///
/// `skipped` 表示这次失败真的已经换到了下一首：只有此时才能说「已跳过」。
/// 自动装载第一首那条路也照这条规矩来（`pause_pending`）。
fn play_failure_text(failure: &PlaybackFailure, skipped: bool) -> &'static str {
    match failure.action {
        // 登录类（登录过期、缺 Cookie / 缺登录用户 id）是全局故障，换一首也一样。
        RecoveryAction::Relogin | RecoveryAction::CheckEntitlement => {
            "账号登录已过期，已停止播放。"
        }
        RecoveryAction::CheckSigner => "这首歌暂时放不出来。签名服务不可用，可在设置里更换。",
        // 按曲目不可播的两种成因分成两句话；都不报歌名，识别交给列表标记。
        RecoveryAction::TrackUnavailable => {
            if skipped {
                "这首在你的账号下没有整曲，已跳过。"
            } else {
                per_track_reason_text(UnplayableReason::NoFullTrack)
            }
        }
        RecoveryAction::PickAnother => {
            if skipped {
                "这首当前取不到，已跳过。"
            } else {
                per_track_reason_text(UnplayableReason::Unavailable)
            }
        }
        RecoveryAction::Undecodable => {
            if skipped {
                "这首的音频解不开，已跳过。"
            } else {
                per_track_reason_text(UnplayableReason::DecodeFailed)
            }
        }
        RecoveryAction::FreeSpace => "本地缓存写入失败，检查磁盘空间。",
        RecoveryAction::Nothing => match failure.stage {
            Stage::Unpack => "本地缓存写入失败，检查磁盘空间。",
            // 参数本身不合法是我们的问题，不该让用户去查网络。
            Stage::Input => "这首歌暂时放不出来。",
            _ => "暂时连不上，检查网络后重试。",
        },
    }
}

/// 按曲目不可播的成因文案（不含「已跳过」）：显式点播没有跳过这个动作，
/// 用户点的是这首歌，程序替他跳到别处就违背了意图。
fn per_track_reason_text(reason: UnplayableReason) -> &'static str {
    match reason {
        UnplayableReason::NoFullTrack => "这首在你的账号下没有整曲。",
        UnplayableReason::Unavailable => "这首当前取不到。",
        UnplayableReason::DecodeFailed => "这首的音频解不开。",
    }
}

/// 自动装载第一首、但不换歌时（全局故障与网络抖动）给用户看的那一句。
///
/// 这条路没有播过声音，登录类不能说「已停止播放」；关于某一首的失败走
/// [`play_failure_text`] 的 `skipped=true`（真的换到下一首时），不经过这里。
fn pending_failure_text(failure: &PlaybackFailure) -> &'static str {
    match failure.action {
        RecoveryAction::Relogin | RecoveryAction::CheckEntitlement => {
            "账号登录已过期，请重新登录。"
        }
        _ => play_failure_text(failure, false),
    }
}

/// 熔断复位判据：声音播到这么多秒才算「真的缓过来」。
const PLAYBACK_RECOVER_SECONDS: f64 = 3.0;

/// 推荐队列请求的客户端截止时间。
///
/// 底层 HTTP 在断网 / 黑洞路由下可能很久才放弃，而推荐是唯一一条「先换队列再拉数据」
/// 的入口：请求不落地，全局 loading 就一直为真，左栏「推荐」会被静默 return（#55）。
/// 10s 取 NN/g 响应时间三限值的上界：超过它必须有可见的失败终态与可打断的入口。
/// 超时只终结界面状态，底层请求仍会在后台自己跑完，结果被 `load_seq` 丢弃。
const RECOMMENDATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// `future::select` 的本地实现：两个 future，谁先完成就用谁的结果。
///
/// 返回 `Some(value)` 表示 `work` 先完成，`None` 表示截止时间先到。
///
/// 拿 `&mut F` 而不是 `F`：`gpui::Task` 被 drop 时会 `set_canceled()` 真正取消任务
/// （`async_task::Task` 的 Drop 行为）。超时分支的调用方需要任务活下来去把那一次
/// 请求跑完，所以所有权必须留在外面，由调用方决定要不要 `detach()`。
/// `futures_lite::future::or` 会吃掉 future，这里不能用它替代。
async fn first_of<F>(
    work: &mut F,
    deadline: impl std::future::Future<Output = ()>,
) -> Option<F::Output>
where
    F: std::future::Future + Unpin,
{
    use std::pin::pin;
    use std::task::Poll;

    let mut deadline = pin!(deadline);
    std::future::poll_fn(move |cx| {
        if let Poll::Ready(value) = std::pin::Pin::new(&mut *work).poll(cx) {
            return Poll::Ready(Some(value));
        }
        match deadline.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// 一次「播出去了没有」的判定材料。
///
/// `PlaybackSnapshot` 有 `pub(crate)` 字段，本 crate 连 `..Default::default()` 都构造不出，
/// 所以判定放在这个自有小结构上，测试可以离线直接喂数据。
struct AttemptProgress {
    /// 最近一次**成功装载**的引擎序号；一旦有装载失败就作废。
    token: Option<u64>,
    load_seq: u64,
    playing: bool,
    position_seconds: f64,
    errored: bool,
}

impl AttemptProgress {
    fn of(snap: &PlaybackSnapshot, token: Option<u64>) -> Self {
        Self {
            token,
            load_seq: snap.load_seq,
            playing: snap.playing,
            position_seconds: snap.position_seconds,
            errored: !snap.error.is_empty(),
        }
    }

    /// 连败该不该清零：**最近一次成功装载**的那首真的播出去若干秒才算。
    ///
    /// 判据刻意不看「此刻有没有声音」：上一首还在放而后面几首装载失败时，ambient
    /// 的播放状态会把计数一直清零，封顶就永远触发不了（真机踩过）。归属到最近一次
    /// 尝试才是业界一致做法——gRPC 的 attempt、Media3 的 `loadTaskId`/`EventTime`、
    /// mpv 挂在 playlist entry 上的 `init_failed` 都是这个形状。
    fn recovered(self) -> bool {
        self.token == Some(self.load_seq)
            && self.playing
            && !self.errored
            && self.position_seconds >= PLAYBACK_RECOVER_SECONDS
    }
}

/// 预取数量：环境变量 `SODAM_PREFETCH_COUNT`（默认 3，解析失败/为 0 用默认）。
fn prefetch_ahead_count() -> usize {
    std::env::var("SODAM_PREFETCH_COUNT")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
        .unwrap_or(3)
}

/// seek 之前产生的完成事件已经失效；UI 只消费序号并跳过该事件。
fn finished_event_is_current(
    finished_seq: u64,
    seek_seq: u64,
    last_finished_seq: &mut u64,
    last_seek_seq: &mut u64,
) -> bool {
    let stale_finished = seek_seq != *last_seek_seq;
    *last_seek_seq = seek_seq;
    let current = finished_seq != *last_finished_seq && !stale_finished;
    // 只消费一次：成功处理过完成事件后回写，否则已上报的 finished 会在
    // 下一页心跳里继续返回 true，自动切换到下一首。
    if current {
        *last_finished_seq = finished_seq;
    }
    current
}

/// 引擎清掉错误时，只有播放栏仍然显示着同一条引擎提示才清空；
/// 期间被播放失败/落闸提示覆盖过就不动它。
fn clear_shown_engine_error(
    engine_error_shown: &mut Option<String>,
    playback_error: &mut Option<String>,
) -> bool {
    let Some(shown) = engine_error_shown.take() else {
        return false;
    };
    if playback_error.as_deref() == Some(shown.as_str()) {
        *playback_error = None;
        true
    } else {
        false
    }
}

/// 这次扫盘的结果还能不能落回状态：档位没变，而且它是最新发起的那次。
///
/// 进设置页、切档位、升级成功都会各发一次后台扫盘。先发的慢扫描晚到，
/// 不能把升级后的新数字盖回旧值，否则又变回「停在打开那一刻」（#248）。
fn estimate_result_is_current(
    current_intent: &sodam_core::quality::QualityIntent,
    current_seq: u64,
    result_intent: &sodam_core::quality::QualityIntent,
    result_seq: u64,
) -> bool {
    current_intent == result_intent && current_seq == result_seq
}

/// 预取并发上限：环境变量 `SODAM_PREFETCH_CONCURRENCY`（默认 2）。
fn prefetch_concurrency() -> usize {
    std::env::var("SODAM_PREFETCH_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
        .unwrap_or(2)
}

#[cfg(test)]
mod batch_upgrade_notice_tests {
    use super::*;

    #[test]
    fn no_higher_only_uses_normal_status() {
        let tally = Tally {
            upgraded: 0,
            failed: 0,
            no_higher: 2,
            unknown_result: 0,
        };
        assert_eq!(
            batch_upgrade_notice(tally, "summary".into()),
            BatchUpgradeNotice::Status("summary".into())
        );
    }

    #[test]
    fn unknown_result_only_uses_normal_status() {
        let tally = Tally {
            upgraded: 0,
            failed: 0,
            no_higher: 0,
            unknown_result: 2,
        };
        assert_eq!(
            batch_upgrade_notice(tally, "summary".into()),
            BatchUpgradeNotice::Status("summary".into())
        );
    }

    #[test]
    fn any_failure_uses_warning() {
        let tally = Tally {
            upgraded: 1,
            failed: 1,
            no_higher: 0,
            unknown_result: 0,
        };
        assert_eq!(
            batch_upgrade_notice(tally, "summary".into()),
            BatchUpgradeNotice::Warning("summary".into())
        );
    }

    #[test]
    fn upgrades_without_failures_use_success() {
        let tally = Tally {
            upgraded: 2,
            failed: 0,
            no_higher: 1,
            unknown_result: 0,
        };
        assert_eq!(
            batch_upgrade_notice(tally, "summary".into()),
            BatchUpgradeNotice::Success("summary".into())
        );
    }
}

#[cfg(test)]
mod upgrade_estimate_tests {
    use super::estimate_result_is_current;
    use sodam_core::quality::QualityIntent;

    /// 只有最新一次扫盘能落回状态：慢扫描晚到、切档位后的旧结果、A→B→A 都要丢掉。
    #[test]
    fn only_newest_estimate_scan_lands() {
        let lossless = QualityIntent::Tier("lossless".into());
        let highest = QualityIntent::Tier("highest".into());
        assert!(estimate_result_is_current(&lossless, 2, &lossless, 2));
        assert!(!estimate_result_is_current(&lossless, 2, &lossless, 1));
        assert!(!estimate_result_is_current(&highest, 2, &lossless, 2));
        assert!(!estimate_result_is_current(&lossless, 3, &lossless, 1));
    }
}

#[cfg(test)]
mod play_failure_flow_tests {
    use super::*;
    use sodam_core::failure::Retryability;

    fn per_track_failure() -> PlaybackFailure {
        PlaybackFailure::new(
            Stage::ResolveStream,
            Retryability::Never,
            RecoveryAction::TrackUnavailable,
            "returned preview stream",
        )
    }

    fn full_unplayable_set() -> UnplayableTracks {
        let mut set = UnplayableTracks::default();
        let failure = per_track_failure();
        for index in 0..UnplayableTracks::CAPACITY {
            set.record_failure(&format!("old-{index}"), &failure);
        }
        set.reset_scan();
        set
    }

    fn queue_with_old_tracks() -> Queue {
        let mut tracks = vec![TrackItem {
            id: "current".into(),
            ..Default::default()
        }];
        tracks.extend((0..UnplayableTracks::CAPACITY).map(|index| TrackItem {
            id: format!("old-{index}"),
            ..Default::default()
        }));
        Queue::new(tracks)
    }

    #[test]
    fn candidate_projection_matches_advance_when_eviction_frees_a_track() {
        let set = full_unplayable_set();
        let mut queue = queue_with_old_tracks();
        let failure = per_track_failure();
        let recorded_at = std::time::Instant::now();
        assert!(has_playable_after_failure(
            &queue,
            &set,
            "current",
            &failure,
            recorded_at,
        ));

        let mut actual = set.clone();
        actual.record_failure_at("current", &failure, recorded_at);
        assert!(advance_failure_queue(&mut queue, &actual));
    }

    #[test]
    fn candidate_projection_matches_advance_when_incoming_is_evicted() {
        let set = full_unplayable_set();
        let mut queue = queue_with_old_tracks();
        let failure = PlaybackFailure::new(
            Stage::ResolveStream,
            Retryability::Transient,
            RecoveryAction::TrackUnavailable,
            "preview stream",
        );
        let recorded_at = std::time::Instant::now();
        assert!(!has_playable_after_failure(
            &queue,
            &set,
            "current",
            &failure,
            recorded_at,
        ));

        let mut actual = set.clone();
        actual.record_failure_at("current", &failure, recorded_at);
        assert!(!advance_failure_queue(&mut queue, &actual));
    }

    #[test]
    fn skipped_copy_waits_for_real_queue_movement() {
        let failure = per_track_failure();
        let decision = decide_play_failure(PlayFailureInput {
            intent: PlayIntent::Now,
            failure: &failure,
            has_candidate: true,
            consecutive_failures: 0,
            mode: PlayMode::ListLoop,
        });
        let mut queue = Queue::new(vec![
            TrackItem {
                id: "current".into(),
                ..Default::default()
            },
            TrackItem {
                id: "next".into(),
                ..Default::default()
            },
        ]);
        let before = queue.current().map(|track| track.id.clone());
        let advanced = advance_failure_queue(&mut queue, &UnplayableTracks::default());
        let skipped = skipped_after_advance(decision, advanced);
        assert!(skipped);
        assert_ne!(queue.current().map(|track| track.id.clone()), before);
        assert!(play_failure_text(&failure, skipped).contains("已跳过"));

        let mut one_track = Queue::new(vec![TrackItem {
            id: "only".into(),
            ..Default::default()
        }]);
        let advanced = advance_failure_queue(&mut one_track, &UnplayableTracks::default());
        assert!(!advanced);
        assert!(!play_failure_text(&failure, false).contains("已跳过"));
    }

    #[test]
    fn attempt_cleanup_distinguishes_current_and_stale_identity() {
        let mut pending = Some(TrackItem {
            id: "track".into(),
            ..Default::default()
        });
        let mut progress_token = Some(7);
        let mut playing = true;
        assert!(clear_attempt_and_check_identity(
            &mut pending,
            &mut progress_token,
            &mut playing,
            false,
            true,
        ));
        assert!(pending.is_none());
        assert!(progress_token.is_none());
        assert!(playing);

        pending = Some(TrackItem {
            id: "old-account".into(),
            ..Default::default()
        });
        progress_token = Some(8);
        playing = true;
        assert!(!clear_attempt_and_check_identity(
            &mut pending,
            &mut progress_token,
            &mut playing,
            false,
            false,
        ));
        assert!(pending.is_none());
        assert!(progress_token.is_none());
        assert!(!playing);
    }

    #[test]
    fn halt_updates_flags_and_calls_the_engine_pause() {
        let mut playback_halted = false;
        let mut playing = true;
        let mut engine_paused = false;
        halt_playback_with(&mut playback_halted, &mut playing, || {
            engine_paused = true;
        });
        assert!(playback_halted);
        assert!(!playing);
        assert!(engine_paused);
    }
}

#[cfg(test)]
mod failure_text_tests {
    use super::*;
    use sodam_core::failure::Retryability;

    /// 界面只说人话：不复述上游技术原文，也不带接口地址。
    #[test]
    fn play_failure_text_is_human_only() {
        let raw = "soda track_v2 failed: https://x.test/a?sign=SECRET: tls connection init failed";
        let signer = "这首歌暂时放不出来。签名服务不可用，可在设置里更换。";
        let login = "账号登录已过期，已停止播放。";
        let no_full_track = "这首在你的账号下没有整曲，已跳过。";
        let unavailable = "这首当前取不到，已跳过。";
        let cache = "本地缓存写入失败，检查磁盘空间。";
        let undecodable_skipped = "这首的音频解不开，已跳过。";
        let offline = "暂时连不上，检查网络后重试。";
        let cant_play = "这首歌暂时放不出来。";
        let at = |stage, action| {
            play_failure_text(
                &PlaybackFailure::new(stage, Retryability::Never, action, raw),
                true,
            )
        };

        assert_eq!(at(Stage::Network, RecoveryAction::Nothing), offline);
        assert_eq!(at(Stage::Transfer, RecoveryAction::Nothing), offline);
        assert_eq!(at(Stage::Unpack, RecoveryAction::Nothing), cache);
        assert_eq!(at(Stage::Input, RecoveryAction::Nothing), cant_play);
        assert_eq!(at(Stage::ResolveStream, RecoveryAction::Relogin), login);
        assert_eq!(
            at(Stage::ResolveStream, RecoveryAction::CheckEntitlement),
            login
        );
        assert_eq!(
            at(Stage::ResolveStream, RecoveryAction::CheckSigner),
            signer
        );
        assert_eq!(
            at(Stage::ResolveStream, RecoveryAction::TrackUnavailable),
            no_full_track
        );
        assert_eq!(
            at(Stage::ResolveStream, RecoveryAction::PickAnother),
            unavailable
        );
        assert_eq!(at(Stage::ResolveStream, RecoveryAction::FreeSpace), cache);
        // 解密失败不再借磁盘话术：说「解不开」。
        assert_eq!(
            at(Stage::Unpack, RecoveryAction::Undecodable),
            undecodable_skipped
        );
        assert_eq!(
            play_failure_text(
                &PlaybackFailure::new(
                    Stage::Unpack,
                    Retryability::Never,
                    RecoveryAction::Undecodable,
                    raw
                ),
                false
            ),
            "这首的音频解不开。"
        );

        for stage in [Stage::Network, Stage::Transfer, Stage::ResolveStream] {
            let text = at(stage, RecoveryAction::Nothing);
            assert!(!text.contains("tls"), "{text}");
            assert!(!text.contains("://"), "{text}");
            assert!(!text.contains("SECRET"), "{text}");
        }
    }

    /// 三句按类文案互不相同、都有英文，且按曲目文案不报歌名。
    #[test]
    fn failure_copy_is_split_by_class_and_translated() {
        let at = |action| {
            play_failure_text(
                &PlaybackFailure::new(
                    Stage::ResolveStream,
                    Retryability::Never,
                    action,
                    "returned preview stream",
                ),
                true,
            )
        };
        let login = at(RecoveryAction::Relogin);
        let no_full_track = at(RecoveryAction::TrackUnavailable);
        let unavailable = at(RecoveryAction::PickAnother);
        let decode_failed = at(RecoveryAction::Undecodable);

        assert_ne!(login, no_full_track);
        assert_ne!(no_full_track, unavailable);
        assert_ne!(login, unavailable);
        assert_ne!(decode_failed, no_full_track);
        assert_ne!(decode_failed, unavailable);
        // 解密失败不再借「检查磁盘空间」的话术。
        assert_ne!(decode_failed, "本地缓存写入失败，检查磁盘空间。");
        assert!(no_full_track.contains("已跳过"), "{no_full_track}");
        assert!(unavailable.contains("已跳过"), "{unavailable}");
        assert!(decode_failed.contains("已跳过"), "{decode_failed}");

        for key in [login, no_full_track, unavailable, decode_failed] {
            let english = Language::English.text(key);
            assert_ne!(english, key, "英文词典缺少：{key}");
            // 被跳过的曲目不报歌名：文案是静态的，不含任何曲目标题占位符。
            assert!(!key.contains("{"), "{key}");
        }
    }

    /// 没有真的换到下一首时用的那套措辞（`skipped=false`）不能说「已跳过」；
    /// 自动装载第一首那条路的登录类提示也不能说「已停止播放」。
    #[test]
    fn non_skipping_copy_does_not_claim_skipped() {
        let at = |action| {
            play_failure_text(
                &PlaybackFailure::new(Stage::ResolveStream, Retryability::Never, action, "detail"),
                false,
            )
        };
        for key in [
            at(RecoveryAction::TrackUnavailable),
            at(RecoveryAction::PickAnother),
            at(RecoveryAction::Undecodable),
        ] {
            assert!(!key.contains("已跳过"), "{key}");
            let english = Language::English.text(key);
            assert_ne!(english, key, "英文词典缺少：{key}");
        }

        // 自动装载第一首时还没开始播放，登录类不能说「已停止播放」。
        let login = pending_failure_text(&PlaybackFailure::new(
            Stage::ResolveStream,
            Retryability::Never,
            RecoveryAction::Relogin,
            "detail",
        ));
        assert!(login.contains("请重新登录"), "{login}");
        assert!(!login.contains("已停止播放"), "{login}");
        let english = Language::English.text(login);
        assert_ne!(english, login, "英文词典缺少：{login}");
    }

    /// 「已停止播放」只能给真的会落闸的点播入口；预装仍说重新登录。
    #[test]
    fn stopped_playback_copy_only_when_point_playback_halts() {
        let login = PlaybackFailure::new(
            Stage::ResolveStream,
            Retryability::Never,
            RecoveryAction::Relogin,
            "detail",
        );
        for (intent, expected_halt) in [
            (PlayIntent::Now, Halt::Playback),
            (PlayIntent::PrepareFirst, Halt::None),
        ] {
            let decision = decide_play_failure(PlayFailureInput {
                intent,
                failure: &login,
                has_candidate: false,
                consecutive_failures: 0,
                mode: PlayMode::ListLoop,
            });
            assert_eq!(decision.halt, expected_halt, "{intent:?}");
            let text = if intent == PlayIntent::Now {
                play_failure_text(&login, false)
            } else {
                pending_failure_text(&login)
            };
            assert_eq!(
                text.contains("已停止播放"),
                intent == PlayIntent::Now,
                "{text}"
            );
        }
    }

    /// 共用说法里不该再出现 `{err}` 占位符——那等于把原文再塞回界面。
    #[test]
    fn shared_failure_texts_carry_no_placeholders() {
        for text in [REMOTE_TEXT, SAVE_TEXT, RETRY_TEXT] {
            assert!(!text.contains("{err}"), "{text}");
            assert!(!text.contains("：:"), "{text}");
        }
    }
}

#[cfg(test)]
mod prefetch_policy_tests {
    use super::*;
    use sodam_core::failure::Retryability;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    /// 逐曲冷却只按时间判定，60 秒到点即放行，没有「永久」分支。
    #[test]
    fn cooldown_expires_and_has_no_permanent_branch() {
        let failed_at = Instant::now();
        assert!(prefetch_cooldown_active(failed_at, failed_at));
        assert!(prefetch_cooldown_active(
            failed_at,
            failed_at + PREFETCH_RETRY_COOLDOWN - Duration::from_millis(1)
        ));
        assert!(!prefetch_cooldown_active(
            failed_at,
            failed_at + PREFETCH_RETRY_COOLDOWN
        ));
        assert!(!prefetch_cooldown_active(
            failed_at,
            failed_at + Duration::from_secs(3600)
        ));
    }

    /// 冷却表到上限时淘汰最旧的一条：只影响重试顺序，不形成永久条目。
    #[test]
    fn cooldown_table_caps_at_256_and_evicts_the_oldest() {
        let base = Instant::now();
        let mut cooldown = HashMap::new();
        for index in 0..=256 {
            note_prefetch_cooldown(
                &mut cooldown,
                &format!("track-{index}"),
                base + Duration::from_millis(index as u64),
            );
        }
        assert_eq!(cooldown.len(), 256);
        assert!(!cooldown.contains_key("track-0"), "最旧的条目应先出局");
        assert!(cooldown.contains_key("track-1"));
        assert!(cooldown.contains_key("track-256"));
    }

    /// 无法归类、可重试性为 `Never` 的失败不能变成永久黑名单：它只进冷却。
    ///
    /// 对应 #117 的三种来源：非鉴权业务码、未识别的 HTTP 状态码。
    /// （解密失败后来归成了「解不开」，按曲目走，见下。）按曲目类与全局类
    /// 仍各走自己的出口，三者的判据是同一份失败分类。
    #[test]
    fn unclassified_never_failures_route_to_cooldown_not_a_permanent_ban() {
        let cooldown = [
            PlaybackFailure::new(
                Stage::ResolveStream,
                Retryability::Never,
                RecoveryAction::Nothing,
                "api business code",
            ),
            PlaybackFailure::new(
                Stage::ResolveStream,
                Retryability::Never,
                RecoveryAction::Nothing,
                "http request failed: status 400",
            ),
        ];
        for failure in cooldown {
            assert_eq!(
                prefetch_failure_route(&failure),
                PrefetchFailureRoute::Cooldown,
                "{failure:?}"
            );
        }

        let per_track = PlaybackFailure::new(
            Stage::ResolveStream,
            Retryability::Never,
            RecoveryAction::TrackUnavailable,
            "returned preview stream",
        );
        assert_eq!(
            prefetch_failure_route(&per_track),
            PrefetchFailureRoute::PerTrack
        );

        // 解密失败归成的「解不开」走按曲目分支：进不可播集合，不进 60 秒逐曲冷却。
        // （真实 SodaError → Undecodable 的分类断言在 sodam-core 的 failure / prefetch 测试里。）
        let decode = PlaybackFailure::new(
            Stage::Unpack,
            Retryability::Never,
            RecoveryAction::Undecodable,
            "decrypted size mismatch",
        );
        assert_eq!(
            prefetch_failure_route(&decode),
            PrefetchFailureRoute::PerTrack,
            "{decode:?}"
        );

        let signer = PlaybackFailure::new(
            Stage::ResolveStream,
            Retryability::Never,
            RecoveryAction::CheckSigner,
            "signer error",
        );
        assert_eq!(
            prefetch_failure_route(&signer),
            PrefetchFailureRoute::Suspend
        );
    }
}

#[cfg(test)]
mod recommendation_gate_tests {
    use super::source_guard::block_on;
    use super::*;

    /// 截止时间必须真的能打断「一直在等」的请求，而不是只写一个常量。（#55）
    #[test]
    fn deadline_fires_without_a_result() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let mut work = std::future::pending::<u8>();
        let outcome = block_on(first_of(&mut work, async {
            std::thread::sleep(Duration::from_millis(10));
        }));
        assert_eq!(outcome, None, "超时必须以「没有结果」的形态返回");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "不该等到请求自己结束"
        );
    }

    /// 结果先到时不能被截止时间抢走。
    #[test]
    fn early_result_wins_over_the_deadline() {
        let mut work = std::future::ready(7u8);
        let outcome = block_on(first_of(&mut work, std::future::pending::<()>()));
        assert_eq!(outcome, Some(7));
    }

    /// 超时分支必须 `detach()` 后台任务，而不是让它在 select 结构里被丢掉。
    ///
    /// 第一版实现真犯过这个错：`gpui::Task` drop 时会走到 `async_task::Task::drop`
    /// 的 `set_canceled()`，于是「界面不再等」连带把请求也取消了。写这条守卫时
    /// `test-support` 还没进依赖、造不出真 `Task`；现在它已在 dev-dependencies 里，
    /// 升级成运行时断言留给后续票，这里先保持源码约束：超时分支的代码里必须
    /// 出现 `detach()`。
    #[test]
    fn timeout_branch_detaches_instead_of_dropping_the_task() {
        let source = include_str!("app_actions.rs");
        let branch = source
            .split("if result.is_none()")
            .nth(1)
            .expect("超时分支应当存在");
        let branch = &branch[..branch.find("let _ = this.update").unwrap_or(branch.len())];
        assert!(
            branch.contains("detach()"),
            "超时后必须 detach 后台任务，否则请求会被真正取消：{branch}"
        );
    }

    /// 截止时间要落在 NN/g 的那个界里：超过 10s 必须有可打断的失败终态。
    #[test]
    fn deadline_is_in_the_interactive_budget() {
        assert!(RECOMMENDATION_DEADLINE >= std::time::Duration::from_secs(1));
        assert!(RECOMMENDATION_DEADLINE <= std::time::Duration::from_secs(10));
    }

    /// 左栏「发现」只打开发现页，不能原地启动推荐装载或替换当前播放队列。
    #[test]
    fn opening_discover_never_starts_or_replaces_playback_queue() {
        let source = include_str!("app_actions.rs");
        let body = source
            .split("pub fn activate_recommendation")
            .nth(1)
            .expect("activate_recommendation 应当存在");
        let body = &body[..body.find("fn ensure_discover_loaded").unwrap_or(body.len())];
        assert!(
            !body.contains("start_recommendation("),
            "发现页不能直接启动推荐播放队列"
        );
        assert!(body.contains("set_nav(Nav::Home"), "必须先切到发现页");
        assert!(
            body.contains("ensure_discover_loaded"),
            "发现页应加载独立推荐缓存"
        );
        let ensure = source
            .split("fn ensure_discover_loaded")
            .nth(1)
            .expect("ensure_discover_loaded 应当存在");
        let ensure = &ensure[..ensure.find("fn load_discover").unwrap_or(ensure.len())];
        assert!(ensure.contains("load_discover(cx)"));
        assert!(!ensure.contains("start_recommendation("));
    }
}

/// 测试共用的小工具：源码守卫按函数切出函数体，阻塞等一次性回执。
#[cfg(test)]
mod source_guard {
    /// 一个极简的单线程阻塞执行器：只要能把 future 轮流 poll 到完成即可。
    pub(super) fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll};

        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// 切出某个函数的函数体：源码字符串守卫都要按函数看，不然会扫到隔壁。
    pub(super) fn body_of<'a>(source: &'a str, owner: &str) -> &'a str {
        let body = source
            .split(owner)
            .nth(1)
            .unwrap_or_else(|| panic!("{owner} 应当存在"));
        let end = ["\n    pub fn ", "\n    pub(crate) fn ", "\n    fn "]
            .iter()
            .filter_map(|marker| body.find(marker))
            .min()
            .unwrap_or(body.len());
        &body[..end]
    }
}

#[cfg(test)]
mod settings_reload_source_guards {
    use super::source_guard::body_of;

    /// 外部改 eq 必须推给引擎；否则热重载后保存的 EQ 不会生效。
    #[test]
    fn external_eq_change_is_pushed_to_engine() {
        let source = include_str!("app_actions.rs");
        let body = body_of(source, "fn apply_external_settings");
        let compact: String = body.split_whitespace().collect();
        assert!(
            compact.contains("self.engine.set_eq("),
            "apply_external_settings 必须把 eq 推给引擎"
        );
    }
}

#[cfg(test)]
mod eq_drag_source_guards {
    use super::source_guard::body_of;

    /// 心跳要补落盘 EQ 拖动，并在拖动期间保持热档。
    #[test]
    fn heartbeat_flushes_and_keeps_hot_for_eq_drag() {
        let body = body_of(include_str!("app_actions.rs"), "fn start_heartbeat");
        assert!(
            body.contains("root.eq_drag.flush_due("),
            "心跳要补落盘 EQ 拖动"
        );
        assert!(
            body.contains("root.eq_drag.scrubbing()"),
            "EQ 拖动中要保持热档"
        );
    }

    /// 退出两条路都要在 flush 之前收尾待落盘拖动，否则未落盘的改动刷不到。
    #[test]
    fn quit_paths_finish_eq_drag_before_flushing() {
        let app = include_str!("app.rs");
        let request_quit = body_of(app, "fn request_quit");
        let finish_at = request_quit
            .find("self.finish_pending_drag_writes();")
            .expect("request_quit 要收尾待落盘拖动");
        let flush_at = request_quit
            .find("self.settings_writer.flush()")
            .expect("request_quit 要刷尾");
        assert!(
            finish_at < flush_at,
            "request_quit 的拖动收尾必须在 flush 之前"
        );

        let on_quit = body_of(app, "cx.on_app_quit");
        let finish_at = on_quit
            .find("root.finish_pending_drag_writes();")
            .expect("on_app_quit 要收尾待落盘拖动");
        let flush_at = on_quit
            .find("root.settings_writer.flush()")
            .expect("on_app_quit 要刷尾");
        assert!(
            finish_at < flush_at,
            "on_app_quit 的拖动收尾必须在 flush 之前"
        );

        let helper = body_of(
            include_str!("app_actions.rs"),
            "fn finish_pending_drag_writes",
        );
        assert!(
            helper.contains("self.finish_persisted_drags(Self::finish_eq_drag);"),
            "退出收尾助手要调用音量 / EQ 收尾"
        );
        let persisted = body_of(include_str!("app_actions.rs"), "fn finish_persisted_drags");
        assert!(
            persisted.contains("self.finish_volume_drag();"),
            "音量 / EQ 收尾要收尾音量拖动"
        );
        assert!(
            persisted.contains("finish_eq_drag(self)"),
            "音量 / EQ 收尾要收尾 EQ 拖动"
        );
    }

    /// 收进托盘的两条路都要走 abort_slider_drags（含 EQ）。
    #[test]
    fn hide_paths_abort_slider_drags() {
        let app = include_str!("app.rs");
        let handle = body_of(app, "fn handle_close_request");
        assert!(
            handle.contains("self.abort_slider_drags();"),
            "收进托盘要收尾滑条拖动"
        );
        let resolve = body_of(app, "fn resolve_close_prompt");
        assert!(
            resolve.contains("self.abort_slider_drags();"),
            "弹窗选隐藏要收尾滑条拖动"
        );
    }
}

#[cfg(test)]
mod view_takeover_tests {
    use super::source_guard::body_of;

    /// 装载自己那次切页不能算进"用户走开了"。
    ///
    /// 快照必须取在 `begin_queue_switch` 之后。取在前面的话，启动那一下就会被判成
    /// "界面已经换了"，用户什么都没做也进不了播放页——正好是要修的症状的反面。
    /// 真跑的认领覆盖在 `queue_switch_callback_tests`（`test-support` 已进
    /// dev-dependencies）；那个 fixture 不压「快照取的位置」这一点，
    /// 这里继续用源码顺序守住。
    #[test]
    fn snapshot_is_taken_after_the_switch_this_load_does() {
        let source = include_str!("app_actions.rs");
        let body = source
            .split("pub fn start_recommendation")
            .nth(1)
            .expect("start_recommendation 应当存在");
        // 落账体搬进 `recommendation_load_settled` 后，start_recommendation
        // 的下一站就是它。
        let body = &body[..body
            .find("fn recommendation_load_settled")
            .unwrap_or(body.len())];

        let switch_at = body
            .find("begin_queue_switch(QueueOrigin::Feed")
            .expect("推荐装载必须先切到加载页");
        let snapshot_at = body
            .find("let load_nav_seq = self.nav_seq;")
            .expect("装载必须记下开始时的页签代数");
        assert!(
            switch_at < snapshot_at,
            "快照要取在 begin_queue_switch 之后：装载自己切到加载页不算用户走开"
        );
    }

    /// 失败落地不能把人拽回推荐页。
    ///
    /// `set_nav(Nav::Home)` 必须落在 `take_over` 判断里面，否则用户自己切走的页面
    /// 照样会被顶掉。
    #[test]
    fn failure_only_switches_pages_when_the_view_is_taken_over() {
        let source = include_str!("app_actions.rs");
        let body = source
            .split("fn recommendation_failed")
            .nth(1)
            .expect("recommendation_failed 应当存在");
        let body = &body[..body.find("pub fn start_scene_card").unwrap_or(body.len())];

        let guard_at = body
            .find("matches!(take_over, ViewTakeover::Take)")
            .expect("失败跳页必须先看 take_over");
        let nav_at = body
            .find("self.set_nav(Nav::Home")
            .expect("失败终态仍然要能回到推荐页");
        assert!(
            guard_at < nav_at,
            "失败跳页必须落在 take_over 判断里面，否则用户走开也会被拽回推荐页"
        );
    }

    /// 装载回调里不许裸清切换态，一律走 `clear_own_queue_switch`。
    ///
    /// 裸清等于替别人撤加载页：用户这期间点开的歌单会被提前收掉，屏幕上先露出
    /// 旧队列内容，等歌单回来再跳一次。这条守着所有会写切换态的装载路径。
    #[test]
    fn queue_switch_state_is_never_cleared_bare_in_load_paths() {
        let source = include_str!("app_actions.rs");
        // 落账体搬进 `*_load_settled` 后，写切换态的地方跟着搬：入口不再直接碰，
        // 守卫盯住落账方法本身（认领走 `clear_own_queue_switch`，这里查的是不裸清）。
        for owner in [
            "pub fn start_recommendation",
            "pub(crate) fn activate_recommended_queue",
            "pub fn start_scene_queue",
            "pub fn start_scene_card",
            "pub fn start_scene_playlist",
            "fn recommendation_load_settled",
            "fn scene_radio_load_settled",
            "fn scene_playlist_load_settled",
        ] {
            assert!(
                !body_of(source, owner).contains("switching_queue = None"),
                "{owner} 里不许裸清切换态，走 clear_own_queue_switch"
            );
        }
    }

    /// 装载结果落地前先确认：这次换队还是不是它发起的。
    ///
    /// 请求序号对得上，只说明没有更晚的同类请求。换队序号是另一条账——任何一次
    /// `begin_queue_switch` 都会把它推走，所以「请求序号还对」不等于「这次换队还是
    /// 自己那一轮」。少了这步确认，用户自己挑的队列会被一个迟到的装载顶掉。
    #[test]
    fn load_results_only_land_when_they_still_own_the_switch() {
        let source = include_str!("app_actions.rs");
        // 电台 / 歌单的落账体搬进各自的 `*_load_settled`，成功的换队列又收进了
        // `replace_queue_with_loaded_tracks`：落账动作必须仍写在认领
        // 之后——helper 本身不认领，谁调它谁已经认领过了。
        for owner in [
            "fn scene_radio_load_settled",
            "fn scene_playlist_load_settled",
        ] {
            let body = body_of(source, owner);
            let claim_at = body
                .find("clear_own_queue_switch(switch_seq)")
                .unwrap_or_else(|| panic!("{owner} 必须先确认换队还是不是自己发起的，再动队列"));
            let land_at = body
                .find("replace_queue_with_loaded_tracks(")
                .unwrap_or_else(|| panic!("{owner} 落账必须走 replace_queue_with_loaded_tracks"));
            assert!(
                land_at > claim_at,
                "{owner} 里落账必须在认领之后：不是自己那次就不许动队列"
            );
        }
        // 激活方法自己认领、自己换队列：`queue.replace` 每一处都得在确认之后。
        let body = body_of(source, "pub(crate) fn activate_recommended_queue");
        let claim_at = body
            .find("clear_own_queue_switch(ticket.switch_seq)")
            .expect("activate_recommended_queue 必须先确认换队还是不是自己发起的");
        for (at, _) in body.match_indices("queue.replace(") {
            assert!(
                at > claim_at,
                "activate_recommended_queue 里 queue.replace 必须在确认之后"
            );
        }
    }

    /// 换登录身份必须作废在飞的换队装载，并保住挡住串号的几行。
    ///
    /// 在途点播、引擎装载、进度计时、落闸和连败计数删了也不会让别的测试变红，
    /// 但都会把旧账号的状态带进新账号，一并钉住。
    ///
    /// 登录前发起的推荐 / 歌单 / 电台装载带着旧 Cookie 在飞，回来时序号若还对得上
    /// 就会换队列并直接开播——旧账号的内容在新账号名下播出来。这些行只在
    /// `reset_playback_for_new_identity` 里调（登录与登出共用那个入口），
    /// 删掉其他测试照样绿，靠这条源码守卫钉住。
    #[test]
    fn identity_reset_abandons_pending_queue_switch() {
        let source = include_str!("app_actions.rs");
        let body = body_of(source, "fn reset_playback_for_new_identity");
        // 去掉空白再匹配：rustfmt 折行不该让守卫失效。
        let compact: String = body.split_whitespace().collect();
        assert!(
            compact.contains("self.abandon_queue_switch();"),
            "换身份要作废在飞的换队装载，否则旧账号的内容在新账号名下开播"
        );
        for (line, why) in [
            ("self.engine.stop_and_forget()", "旧曲目要连曲目身份停掉"),
            (
                "self.play_seq=self.play_seq.wrapping_add(1);",
                "在途下载回来后不能认领",
            ),
            ("self.playback_error=None;", "旧账号的错误不能带到新账号"),
            (
                "self.recommendation_error=None;",
                "旧账号的推荐失败屏不能带到新账号",
            ),
            ("self.playing=false;", "界面不能还显示在播"),
            (
                "self.lyrics_resume_pending=false;",
                "旧账号留下的恢复标记不能叫醒新账号的重绘",
            ),
            (
                "self.pending_track=None;",
                "在途点播不清会吞掉新账号的播放点击",
            ),
            ("self.pending_engine_load=None;", "在途引擎装载不能留着等"),
            ("self.progress_token=None;", "在途进度计时不能留着等"),
            (
                "self.playback_halted=false;",
                "旧账号的落闸不能挡住新账号续播",
            ),
            (
                "self.consecutive_failures=0;",
                "旧账号的连败计数不能记到新账号头上",
            ),
        ] {
            assert!(compact.contains(line), "{line} 不能删：{why}");
        }
        // 顺序与实参：先取引擎的忘掉请求序号，再原样交给 reset_identity 当闸门目标。
        let stop_at = compact
            .find("letforget_seq=self.engine.stop_and_forget();")
            .expect("reset 要先取 forget_seq");
        let reset_at = compact
            .find("self.play_reporter.reset_identity(self.settings.clone(),forget_seq);")
            .expect("reset_identity 要拿 forget_seq 当闸门目标");
        assert!(stop_at < reset_at, "先取 forget_seq，再 reset_identity");
        // 登出那条路靠同一个入口覆盖，不许再单独调一遍。
        let logout: String = body_of(source, "fn clear_identity_state")
            .split_whitespace()
            .collect();
        assert!(
            !logout.contains("self.abandon_queue_switch();"),
            "已经在 reset 里作废过了，重复调用要删"
        );
    }

    /// 旧轮询任务靠代际作废：忘了发新代际、或者漏了回写前的校验，守卫等于没有（#353）。
    ///
    /// 这些都在异步回调里，没有真机跑不出来；退一步守住"结构性"的那几行。
    #[test]
    fn start_login_retires_the_previous_poll_task() {
        let body = body_of(include_str!("app_actions.rs"), "fn start_login");
        assert!(
            body.contains("self.login_epoch = self.login_epoch.wrapping_add(1);"),
            "每次发起登录都要换代"
        );
        assert!(
            body.contains("!root.login_modal_visible()"),
            "关着弹层不该再自动换码，否则会背着用户一直建码"
        );
        assert!(
            body.contains("LoginState::Failed(message.clone());"),
            "轮次跑完要落到失败态，不能停在等待态"
        );
        // 判额度、自增是两个动作，只做前一个的话计数永远推不动，额度形同虚设（#353）。
        assert!(
            body.contains("let Some(renewals) = Self::take_renewal(root.login_renewals) else {"),
            "过期换码要先领额度"
        );
        assert!(
            body.contains("root.login_renewals = renewals;"),
            "领到的额度要记回 Root，否则下一次还在原地"
        );

        // 守卫必须写在回写之前：写在后头等于没守，光看 contains 看不出来。
        // 用 rfind 定位同一次回写，别拿固定字节窗口去切——源码里全是中文，切在多字节边界会 panic。
        let assert_guarded = |needle: &str, why: &str| {
            let at = body
                .find(needle)
                .unwrap_or_else(|| panic!("{why}：找不到 {needle}"));
            let update_at = body[..at]
                .rfind("this.update(cx")
                .unwrap_or_else(|| panic!("{why}：{needle} 前面没有回写"));
            assert!(
                body[update_at..at].contains("root.login_epoch != login_epoch"),
                "{why}：{needle} 那次回写没按代际校验"
            );
        };
        assert_guarded("root.login = LoginState::Waiting {", "写 Waiting");
        assert_guarded("root.settings.apply_login_cookie(&cookie)", "登录成功落库");

        // 光守两处不够：`start_login` 里每处回写都手抄了一遍代际判断，漏掉第 N 处
        // 就是旧码把结果写进新码。按 `this.update(cx` 切段，一段只放一次回写，
        // 逐段要求守卫在位。别用固定字节数切：切短了冤枉、切长了会捞到下一段的守卫。
        let mut checked = 0;
        let mut cursor = 0;
        while let Some(offset) = body[cursor..].find("this.update(cx") {
            let at = cursor + offset;
            let end = body[at + 1..]
                .find("this.update(cx")
                .map_or(body.len(), |next| at + 1 + next);
            assert!(
                body[at..end].contains("root.login_epoch != login_epoch"),
                "start_login 第 {} 处回写没按代际校验",
                checked + 1
            );
            checked += 1;
            cursor = at + 1;
        }
        assert!(checked >= 8, "start_login 的回写点不该少于 8 处");
    }

    /// 关窗询问收尾（resolve_close_prompt）要复位「待收焦点」。这条路径要 `&mut Window`，
    /// 用源码守卫锁住那段：复位必须落在取出 prompt 之后、真正按动作分派之前。
    #[test]
    fn resolve_close_prompt_resets_modal_focus_pending() {
        let body = body_of(include_str!("app.rs"), "fn resolve_close_prompt");
        let after_take = body
            .split("let Some(prompt) = self.close_prompt.take()")
            .nth(1)
            .expect("resolve_close_prompt 要先取出 prompt");
        let before_dispatch = after_take
            .split("match action")
            .next()
            .expect("按动作分派之前");
        assert!(
            before_dispatch.contains("self.reset_modal_focus_state();"),
            "关窗询问收尾要在取出 prompt 之后、分派动作之前重置弹窗焦点状态"
        );
    }

    /// 换码额度是 3 张：前 3 次拿得走，第 4 次起返回 `None`。
    ///
    /// 上限写死 3：改常数这条会红。
    #[test]
    fn login_renewal_budget_runs_out_at_the_cap() {
        use super::Root;
        assert_eq!(
            Root::take_renewal(0),
            Some(1),
            "第一张要放行，并记下用过一张"
        );
        assert_eq!(Root::take_renewal(1), Some(2), "第二张要放行");
        assert_eq!(Root::take_renewal(2), Some(3), "第三张要放行");
        assert_eq!(Root::take_renewal(3), None, "第 4 张要收手");
        assert_eq!(Root::take_renewal(4), None, "越过上限只会更该收手");
    }

    /// 用户主动重开要把额度和刹车一起清零，否则新弹层还卡在上一轮的账上（#353）。
    #[test]
    fn restart_login_resets_budget_before_starting() {
        let body = body_of(include_str!("app_actions.rs"), "fn restart_login");
        let start_at = body
            .find("self.start_login(cx);")
            .expect("重开登录最终要发起登录");
        let renew_at = body
            .find("self.login_renewals = 0;")
            .expect("重开登录要清零换码额度");
        assert!(renew_at < start_at, "额度必须在新一轮开始之前清零");
        let brake_at = body
            .find("self.login_refreshed_at = None;")
            .expect("重开登录要清掉上一次的换码时间");
        assert!(brake_at < start_at, "刹车必须在新一轮开始之前清掉");
    }

    /// 听歌模式接管加载态时，在飞的推荐装载必须一起作废。
    ///
    /// 不作废的话旧回调回来会把 `loading_recommendation` 清掉，心跳接着去起翻页、
    /// 把 `recommendation_request_seq` 推走，本次结果回来直接判过期，它自己那次
    /// 切换态就没人收了。
    #[test]
    fn scene_load_invalidates_a_pending_recommendation() {
        let body = body_of(include_str!("app_actions.rs"), "pub fn start_scene_queue");
        body.find("self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);")
            .expect("接管加载态的同时必须把在飞的推荐装载作废");

        let bump_at = body
            .find("self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);")
            .expect("每次装载都要推进请求序号");
        let capture_at = body
            .find("let request_seq = self.recommendation_request_seq;")
            .expect("回调要拿本次装载的请求序号");
        assert!(
            bump_at < capture_at,
            "序号先推进再记，否则本次装载自己就被判成过期"
        );
    }

    /// 用户自己换队之后，被顶掉的装载留下的加载态也要一起收掉。
    ///
    /// 推荐 / 听歌模式那条请求没有截止时间，序号不推的话，被作废的装载回来之前
    /// `loading_recommendation` 一直挂着，「推荐」和「重试」都被拦掉。被顶掉的回调
    /// 认领不到，这一格只能由作废的一方收。
    #[test]
    fn abandoning_a_queue_switch_drops_the_loading_state() {
        let body = body_of(include_str!("app_actions.rs"), "fn abandon_queue_switch");
        assert!(
            body.contains("self.loading_recommendation = false;"),
            "作废在飞装载的同时必须复位加载态，否则「推荐」/「重试」被永久拦掉"
        );
        for seq in [
            "self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);",
            "self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);",
        ] {
            assert!(
                body.contains(seq),
                "作废时要把请求序号推走，否则旧回调回来照样写状态：{seq}"
            );
        }
    }

    /// 换到电台 / 歌单之后，在飞的推荐分页不许再追进来。
    ///
    /// 分页只认请求序号，而电台 / 歌单这两条路不走 `abandon_queue_switch`。不推的话，
    /// 电台先落地、分页随后到，序号还对得上，`is_feed_like()` 也认电台是自己人——
    /// 这一页推荐就被 append 进电台队列，心跳接着往里加。
    #[test]
    fn switching_to_another_source_invalidates_pending_pagination() {
        let source = include_str!("app_actions.rs");
        for owner in ["pub fn start_scene_card", "pub fn start_scene_playlist"] {
            let body = body_of(source, owner);
            for needle in [
                "self.recommendation_load_seq = self.recommendation_load_seq.wrapping_add(1);",
                "self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);",
                // 被作废的装载回来会直接 return，加载态得由换源的一方收。
                "self.loading_recommendation = false;",
            ] {
                assert!(
                    body.contains(needle),
                    "{owner} 换到别的源，推荐那条线的在飞请求必须一起作废：{needle}"
                );
            }
        }
        // 另一个方向：换队在飞时不许起分页，否则这一页回来队列已经换完了。
        assert!(
            body_of(source, "pub(crate) fn load_more_recommendation")
                .contains("if self.switching_queue.is_some()"),
            "换队在飞期间不许发起推荐分页"
        );
    }

    /// 歌单详情的加载态和队列装载的加载态是两件事，不能共用一个 flag。
    ///
    /// 共用的话两个方向都说不清归谁：一次换队会把详情请求的加载态一起复位；详情请求
    /// 回来又会替新的歌单 / 电台装载把加载态清掉，进门守卫就形同虚设。
    #[test]
    fn playlist_detail_loading_has_its_own_flag() {
        let source = include_str!("app_actions.rs");
        let detail = body_of(source, "pub fn open_playlist");
        assert!(
            detail.contains("loading_playlist_detail"),
            "详情请求用自己的加载态"
        );
        for owner in ["fn begin_queue_switch", "fn abandon_queue_switch"] {
            assert!(
                !body_of(source, owner).contains("loading_playlist_detail"),
                "{owner} 只处理队列装载，不许碰详情请求的加载态"
            );
        }
        assert!(
            include_str!("views/mod.rs").contains("root.loading_playlist_detail"),
            "Library 页的加载态要读详情请求自己的 flag"
        );
    }

    /// 退掉详情页之后，在飞的那次详情请求回来不许把这一页顶回来。
    ///
    /// 认的是代数：关掉详情页就推一格，回调比不过就整份丢掉，加载态和
    /// `open_playlist` 都不动。少了这道，退出后几秒页面又自己跳回详情页。
    #[test]
    fn a_superseded_playlist_detail_never_lands() {
        let source = include_str!("app_actions.rs");
        let body = body_of(source, "pub fn open_playlist");
        let claim_at = body
            .find("root.playlist_detail_seq != detail_seq")
            .expect("详情回调必须先按代数认领");
        for later in [
            "root.loading_playlist_detail = false;",
            "root.open_playlist = Some(",
        ] {
            let at = body
                .find(later)
                .unwrap_or_else(|| panic!("{later} 应当存在"));
            assert!(at > claim_at, "{later} 必须在认领之后");
        }
        assert!(
            body_of(source, "fn close_playlist_detail")
                .contains("self.playlist_detail_seq = self.playlist_detail_seq.wrapping_add(1);"),
            "关掉详情页要把在飞的那次请求作废"
        );
    }
}

#[cfg(test)]
mod external_open_tests {
    use super::*;

    /// 守住院落里最容易犯的回归：把本地路径当 URL 交给 `open_url`。
    #[test]
    fn config_and_log_entries_use_path_semantics_and_repo_entry_uses_url() {
        assert!(matches!(config_open_target(), ExternalOpen::Path(_)));
        assert!(matches!(log_directory_open_target(), ExternalOpen::Path(_)));
        assert!(matches!(repository_open_target(), ExternalOpen::Url(_)));
    }

    #[test]
    fn seek_invalidates_finished_event_from_before_the_seek() {
        let mut last_finished = 0;
        let mut last_seek = 0;
        assert!(finished_event_is_current(
            1,
            0,
            &mut last_finished,
            &mut last_seek
        ));
        assert_eq!(last_finished, 1);
        // 同一个完成事件不能被连续两拍都消费。
        assert!(!finished_event_is_current(
            1,
            0,
            &mut last_finished,
            &mut last_seek
        ));
        // seek 会让 seek 前积压的完成事件失效。
        assert!(!finished_event_is_current(
            2,
            1,
            &mut last_finished,
            &mut last_seek
        ));
        // 首次消费后回写，让下一首的新完成事件仍能推进。
        assert!(finished_event_is_current(
            3,
            1,
            &mut last_finished,
            &mut last_seek
        ));
        assert_eq!(last_finished, 3);
    }

    #[test]
    fn first_real_completion_after_startup_still_advances() {
        let mut last_finished = 7;
        let mut last_seek = 3;
        assert!(finished_event_is_current(
            8,
            3,
            &mut last_finished,
            &mut last_seek
        ));
    }
}

#[cfg(test)]
mod playback_budget_tests {
    use super::*;
    use crate::ui::i18n::Language;

    fn progress(token: Option<u64>, seq: u64, playing: bool, at: f64) -> AttemptProgress {
        AttemptProgress {
            token,
            load_seq: seq,
            playing,
            position_seconds: at,
            errored: false,
        }
    }

    /// 复位必须归属到**最近一次成功装载**：上一首还在放不算缓过来。
    #[test]
    fn streak_resets_only_for_the_latest_attempt() {
        let fresh = progress(Some(7), 7, true, PLAYBACK_RECOVER_SECONDS).recovered();
        assert!(fresh, "最新一次尝试播满了就该复位");
        // 装载失败把 token 作废之后，旧曲继续播放不该抵账
        let stale = progress(None, 5, true, 90.0).recovered();
        assert!(!stale, "上一首还在放不该抵账");
        // 引擎已经翻到别的装载序号
        let newer = progress(Some(6), 7, true, 90.0).recovered();
        assert!(!newer, "进展属于别的尝试");
    }

    /// 归属对了，还要真的播出去若干秒、且没报错。
    #[test]
    fn streak_needs_audible_progress() {
        let early = progress(Some(3), 3, true, PLAYBACK_RECOVER_SECONDS - 0.1).recovered();
        assert!(!early, "刚交给引擎不该清零");
        let paused = progress(Some(3), 3, false, 90.0).recovered();
        assert!(!paused, "暂停中不该复位");
        let mut broken = progress(Some(3), 3, true, 90.0);
        broken.errored = true;
        assert!(!broken.recovered(), "带错误不该复位");
    }

    /// 封顶的数字改动必须连带那句用户看到的文案。
    #[test]
    fn halt_threshold_matches_the_copy() {
        let shown = Language::Chinese.text("连续 3 首没播出来，已暂停");
        let hits = shown.contains(&sodam_core::play_failure::PLAY_FAILURE_HALT_AFTER.to_string());
        assert!(hits, "{shown}");
    }
}

/// 这一拍是否刚从暂停切到播放。
///
/// 两个来源缺一不可：`pending` 是 `toggle_play` 按下播放时留的标记（连点暂停/播放
/// 也不会漏），`was_playing` 覆盖换曲后引擎自己开始播的情况。
fn lyrics_resumed(playing: bool, pending: bool, was_playing: bool) -> bool {
    playing && (pending || !was_playing)
}

/// ticker 一拍的决定：睡多久、要不要叫醒渲染。
///
/// 走字期间的重绘由帧回调续（见 `app.rs` 里逐字高亮那段），ticker 平时不 notify，
/// 只在**恢复播放**那一拍补一次；不走字时按「下一句还有多远」睡，并在下一句已经
/// 开始、渲染侧还没跟上时补一次叫醒。
///
/// `resumed`：这一拍刚从暂停切到播放（`Root::lyrics_resume_pending`，或引擎自己
/// 开始播）。
fn lyrics_tick_plan(
    revealing: bool,
    resumed: bool,
    position: f64,
    next_start: Option<f64>,
    active_line_changed: bool,
) -> (std::time::Duration, bool) {
    if revealing {
        // 暂停时没人叫醒，恢复播放那一拍必须补一次：渲染侧可能已经跑过一帧、
        // 读到的还是暂停快照，走字的帧链没起来，不补就一直停在那儿。
        return (LYRICS_TICK_IDLE, resumed);
    }
    (
        lyrics_idle_wait(position, next_start),
        lyrics_near_next_line(position, next_start) || active_line_changed,
    )
}

/// 这一行此刻是否"正在走字"（亮光还在推进）。
///
/// 只有同时满足两个条件才算：有逐字时间轴（否则整行瞬间全亮、没有动画），
/// 且还没走到行尾。这是 60fps 节拍的唯一正当理由 ——
/// 实测无逐字轴的歌若仍按 60fps 重绘，会白占近半个核。
pub(crate) fn line_undergoing_reveal(line: &LyricLine, position: f64) -> bool {
    // 下界同样重要：第一句开始前 `lyrics_active` 会回退到 0，
    // 只判上界会让**前奏阶段**也按 60fps 重绘，而画面完全不变。
    line.has_word_timeline && position >= line.start_seconds() && position < line.end_seconds()
}

/// 没有走字动画时，下一拍该睡多久。
///
/// 目标是「下一句开始」那一刻 —— 那时才需要重新点亮并开始走字。
///
/// 为什么要提前 `SAFETY`：`position` 来自音频快照，最多滞后约 100ms。
/// 若直接睡到 `next_start`，可能睡过头，导致新一句的高亮迟到（肉眼是"亮晚了"）。
/// 提前一点醒来最多多跑几拍（下界 8ms），代价远小于迟到。
/// 空闲时"提前量"：在下一句开始前这么久就醒，留出渲染与状态更新的余量。
const LYRIC_IDLE_SAFETY: f64 = 0.1;

/// 歌词 ticker 不需要按帧续的时候睡多久。
///
/// 也是空闲等待的上限：再久就得等主心跳，状态变化会被看到得过于迟钝。
const LYRICS_TICK_IDLE: std::time::Duration = std::time::Duration::from_millis(120);

fn lyrics_idle_wait(position: f64, next_start: Option<f64>) -> std::time::Duration {
    const MIN: f64 = 0.008;
    let max = LYRICS_TICK_IDLE.as_secs_f64();
    match next_start {
        Some(next) if next > position => std::time::Duration::from_secs_f64(
            (next - position - LYRIC_IDLE_SAFETY).clamp(MIN, max),
        ),
        _ => LYRICS_TICK_IDLE,
    }
}

/// 是否已进入「下一句马上开始」的窗口。
///
/// 一旦进入就必须 notify 一次：位置与当前行只在渲染路径里更新，
/// 不 notify 的话下一次醒来仍拿旧位置判定"还没到"，会一直空转到主心跳。
fn lyrics_near_next_line(position: f64, next_start: Option<f64>) -> bool {
    next_start.is_some_and(|next| next - position <= LYRIC_IDLE_SAFETY)
}

/// 歌词滚动的缓出曲线：`1 - (1-t)^3`。
///
/// 起步快、收尾慢，符合"滑到位置"的观感，与官方 `transition: ... ease-out` 一致。
/// 单独抽出来是为了能脱离窗口环境测试（其余滚动逻辑都要 `ScrollHandle`）。
fn lyrics_scroll_ease(progress: f32) -> f32 {
    let progress = progress.clamp(0.0, 1.0);
    // 三次贝塞尔近似 `cubic-bezier(0, 0, 0.58, 1)`（即 CSS 的 ease-out）。
    //
    // 之前用的 `1-(1-t)^3` 首帧就吃掉 17.6% 的位移，峰均比 2.82 ——
    // 起步那一下太猛，肉眼像"弹"过去而不是"滑"过去。
    // 这条曲线首帧 10.2%、峰均比 1.63，加速度更平缓，也正好是 CSS ease-out。
    cubic_bezier_ease_out(progress)
}

/// `cubic-bezier(0, 0, 0.58, 1)` 在给定 x 上的 y 值。
///
/// 贝塞尔参数方程里 x 和 y 都由同一个 t 表达，给定 x 求 y 需要先解出 t。
/// 用二分即可：曲线在两个方向上都是单调的，20 次迭代精度远高于一像素。
fn cubic_bezier_ease_out(x: f32) -> f32 {
    const P1X: f32 = 0.0;
    const P1Y: f32 = 0.0;
    const P2X: f32 = 0.58;
    const P2Y: f32 = 1.0;

    let bezier = |t: f32, p1: f32, p2: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t
    };

    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..20 {
        let mid = (lo + hi) * 0.5;
        if bezier(mid, P1X, P2X) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bezier((lo + hi) * 0.5, P1Y, P2Y)
}

#[cfg(test)]
mod tests {
    use super::{
        cache_upgrade_log_parts, clear_shown_engine_error, current_cover_url,
        line_undergoing_reveal, lyrics_idle_wait, lyrics_near_next_line, lyrics_resumed,
        lyrics_scroll_ease, lyrics_status_key, lyrics_tick_plan, retry_current_original_cover,
        settle_original_cover, LYRICS_TICK_IDLE,
    };
    use sodam_core::cover::CoverOutcome;
    use sodam_core::models::{LyricLine, LyricWord, LyricsKind, TrackItem};
    use sodam_core::upgrade::NotImprovedReason;
    use std::path::PathBuf;

    #[test]
    fn clears_only_the_engine_error_that_is_still_shown() {
        let mut shown = Some("音频输出重配失败，已保留当前输出。".to_string());
        let mut playback = Some("音频输出重配失败，已保留当前输出。".to_string());
        assert!(clear_shown_engine_error(&mut shown, &mut playback));
        assert!(playback.is_none());
        assert!(shown.is_none());

        let mut shown = Some("音频输出重配失败，已保留当前输出。".to_string());
        let mut playback = Some("这一轮没有能播的歌了".to_string());
        assert!(!clear_shown_engine_error(&mut shown, &mut playback));
        assert_eq!(playback.as_deref(), Some("这一轮没有能播的歌了"));
        assert!(shown.is_none());

        let mut shown = None;
        let mut playback = Some("保留".to_string());
        assert!(!clear_shown_engine_error(&mut shown, &mut playback));
        assert_eq!(playback.as_deref(), Some("保留"));
    }

    #[test]
    fn press_keeps_only_the_slider_under_the_pointer() {
        use gpui::{px, size, Bounds, Point};

        // 按在哪个滑条上，就只保留哪个；另一条（上一次丢松手后的残留）要收掉。
        let bounds = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: Point { x: px(x), y: px(y) },
            size: size(px(w), px(h)),
        };
        // 音量条宽度和命中带都取 widget 的常量 / 主题，别手抄 96×32，改布局时用例跟着走。
        let volume = Some(bounds(
            0.0,
            0.0,
            crate::ui::player_bar::VOLUME_TRACK_W,
            crate::ui::player_bar::VOLUME_HIT_H,
        ));
        let progress = Some(bounds(200.0, 0.0, 300.0, 14.0));
        let eq = Some(bounds(0.0, 300.0, 300.0, 180.0));
        let on_volume = Point {
            x: px(50.0),
            y: px(8.0),
        };
        let on_progress = Point {
            x: px(300.0),
            y: px(5.0),
        };
        let on_eq = Point {
            x: px(150.0),
            y: px(350.0),
        };
        let elsewhere = Point {
            x: px(150.0),
            y: px(200.0),
        };
        let overlapping_eq = Some(bounds(200.0, 0.0, 300.0, 180.0));
        let on_overlap = Point {
            x: px(250.0),
            y: px(5.0),
        };

        assert_eq!(
            super::Root::slider_press_keep(volume, progress, eq, on_volume),
            (false, true, true),
            "按音量条：保留音量，收掉残留进度与 EQ"
        );
        assert_eq!(
            super::Root::slider_press_keep(volume, progress, eq, on_progress),
            (true, false, true),
            "按进度条：保留进度，收掉残留音量与 EQ"
        );
        assert_eq!(
            super::Root::slider_press_keep(volume, progress, overlapping_eq, on_overlap),
            (true, false, true),
            "进度条压在画布上：保留进度，收掉残留 EQ"
        );
        assert_eq!(
            super::Root::slider_press_keep(volume, progress, eq, on_eq),
            (true, true, false),
            "按 EQ 画布：保留 EQ，收掉残留音量与进度"
        );
        assert_eq!(
            super::Root::slider_press_keep(volume, progress, eq, elsewhere),
            (true, true, true),
            "点别处：三条残留都收"
        );
        assert_eq!(
            super::Root::slider_press_keep(None, None, None, elsewhere),
            (true, true, true),
            "量不到位置就当三条都不在"
        );
    }

    #[test]
    fn cache_upgrade_log_distinguishes_not_improved_reasons() {
        for (reason, expected) in [
            (NotImprovedReason::PreviewOnly, "preview_only"),
            (NotImprovedReason::PreviewBackoff, "preview_backoff"),
            (NotImprovedReason::NotBetter, "not_better"),
            (NotImprovedReason::NoHigherTier, "no_higher_tier"),
            (NotImprovedReason::AlreadyChecked, "already_checked"),
            (NotImprovedReason::UnknownRank, "unknown_rank"),
        ] {
            let (event, fields) = cache_upgrade_log_parts("track-1", "极高 320k", Some(reason));
            assert_eq!(event, "cache_upgrade_not_improved");
            assert_eq!(
                fields,
                vec![
                    ("track_id", "track-1"),
                    ("quality", "极高 320k"),
                    ("reason", expected),
                ]
            );
        }

        let (event, fields) = cache_upgrade_log_parts("track-1", "无损 871k", None);
        assert_eq!(event, "cache_upgraded");
        assert_eq!(
            fields,
            vec![("track_id", "track-1"), ("quality", "无损 871k")]
        );
    }

    /// 清缓存或淘汰撞上在飞的原图：回调解析出路径但文件已经没了，
    /// 不能交给 `CoverStore` 发布死路径，否则这首歌的歌词页大图
    /// 整个会话都回不来。
    #[test]
    fn vanished_original_cover_is_not_published() {
        let path = PathBuf::from("covers/original/gone.img");
        assert_eq!(
            settle_original_cover(Some(path.clone()), None, |_| false),
            CoverOutcome::Vanished,
            "文件没了就不能发布死路径"
        );
        assert_eq!(
            settle_original_cover(Some(path.clone()), None, |_| true),
            CoverOutcome::Ready { path, color: None },
            "文件还在就直接用"
        );
        assert_eq!(
            settle_original_cover(None, None, |_| true),
            CoverOutcome::Failed,
            "下载失败按失败记一次"
        );
    }

    /// 原图没成功要不要补：清缓存进行中交给它的补偿，当前曲目才自己补。
    #[test]
    fn original_cover_retries_only_current_track_outside_a_cache_clear() {
        assert!(
            retry_current_original_cover(false, Some("url/current"), "url/current"),
            "当前曲目的原图没成功：要补"
        );
        assert!(
            !retry_current_original_cover(false, Some("url/other"), "url/current"),
            "不是当前曲目：不补"
        );
        assert!(
            !retry_current_original_cover(false, None, "url/current"),
            "没有当前曲目：不补"
        );
        assert!(
            !retry_current_original_cover(true, Some("url/current"), "url/current"),
            "清缓存进行中：交给 clear_cache 的补偿"
        );
    }

    /// 应用层链路：原图第一次失败后不用再点按钮，当前曲目自动排第二次并落账。
    #[test]
    fn current_original_retry_chain_needs_no_user_action() {
        use sodam_core::cover::{CoverOutcome, CoverStore};

        let mut store = CoverStore::default();
        let url = "url/current";
        assert!(store.want_original(url));
        assert_eq!(store.drain_original(), vec![url.to_string()]);

        store.complete_original(url, CoverOutcome::Failed);
        assert!(
            retry_current_original_cover(false, Some(url), url),
            "第一次失败后当前曲目要自动补排"
        );
        assert!(store.want_original(url), "补排真的进队列");
        assert_eq!(store.drain_original(), vec![url.to_string()]);

        store.complete_original(
            url,
            CoverOutcome::Ready {
                path: PathBuf::from("/tmp/current.img"),
                color: None,
            },
        );
        assert!(store.original_path(url).is_some(), "第二次成功就落账");
    }

    /// 清缓存/淘汰后补下载要跟歌词页显示同一首歌：pending 优先于队列当前。
    /// 取错口径会让正在装载、还没进队列那首歌的大图补不回来。
    #[test]
    fn cover_restore_url_follows_lyrics_page_track_precedence() {
        let make = |id: &str, cover: &str| TrackItem {
            id: id.to_string(),
            cover: cover.to_string(),
            ..Default::default()
        };
        let pending = make("pending", "url/pending");
        let queued = make("queued", "url/queued");
        let padded = make("padded", "  url/queued  ");

        // pending 在场时歌词页显示它，补下载也得用它。
        assert_eq!(
            current_cover_url(Some(&pending), Some(&queued)).as_deref(),
            Some("url/pending")
        );
        // 没有 pending 才退回队列当前曲目。
        assert_eq!(
            current_cover_url(None, Some(&queued)).as_deref(),
            Some("url/queued")
        );
        // 跟 CoverStore 的 key 一样 trim 过，淘汰反查才对得上。
        assert_eq!(
            current_cover_url(None, Some(&padded)).as_deref(),
            Some("url/queued")
        );
        // 两个都没有就没有可补的封面。
        assert_eq!(current_cover_url(None, None), None);
    }

    fn line(start: f64, end: f64, has_word_timeline: bool) -> LyricLine {
        LyricLine::new(
            start,
            end,
            "测试".to_string(),
            vec![LyricWord {
                start_seconds: start,
                end_seconds: end,
                text: "测试".to_string(),
            }],
            has_word_timeline,
        )
    }

    /// 走字期间 ticker 不再靠 timer 出帧：不 notify，只睡空闲档。
    #[test]
    fn ticker_leaves_reveal_frames_to_the_frame_loop() {
        assert_eq!(
            lyrics_tick_plan(true, false, 10.5, Some(11.0), false),
            (LYRICS_TICK_IDLE, false),
            "走字期间帧回调自己续，ticker 不该再 notify"
        );
    }

    /// 恢复判定的三个来源：连点靠标记，换曲靠 `was_playing` 翻转，稳定播放不重复。
    #[test]
    fn resume_detection_covers_the_missed_pause_tick() {
        // 连点暂停/播放：ticker 没采到暂停那一拍，`was_playing` 仍是 true，靠标记补上。
        assert!(lyrics_resumed(true, true, true), "标记要在这种情况下生效");
        // 换曲后引擎自己开始播：没有标记，靠 was_playing 翻转。
        assert!(lyrics_resumed(true, false, false), "从暂停转成在播要算恢复");
        // 稳定播放：不能每拍都叫醒。
        assert!(!lyrics_resumed(true, false, true), "一直播着不算恢复");
        // 暂停中：标记先留着，等快照翻过来那一拍才生效。
        assert!(!lyrics_resumed(false, true, true), "还在暂停不算恢复");
    }

    /// 暂停→播放那一拍要补一次叫醒。
    ///
    /// 渲染侧可能已经跑过一帧、读到的还是暂停快照（`engine.toggle()` 只是把命令
    /// 排给音频线程），所以那一帧不会请求下一帧；不补的话走字的帧链就断在那儿。
    #[test]
    fn ticker_notifies_once_when_playback_resumes_mid_line() {
        let (_, notify) = lyrics_tick_plan(true, true, 10.5, Some(11.0), false);
        assert!(notify, "恢复播放要把走字的帧链接上");
    }

    /// 下一句已经开始、渲染侧还停在上一句时要补一次叫醒，
    /// 否则那一句要等主心跳（最长 120ms）才点亮。
    #[test]
    fn ticker_notifies_when_a_line_started_without_render() {
        let (_, notify) = lyrics_tick_plan(false, false, 10.2, None, true);
        assert!(notify, "下一句已经开始却没人重绘，要叫醒");
    }

    /// 前奏阶段（第一句还没开始）：离下一句还远、行号也没变，ticker 该安静睡。
    #[test]
    fn ticker_stays_quiet_during_the_intro() {
        let (wait, notify) = lyrics_tick_plan(false, false, 5.0, Some(10.0), false);
        assert!(!notify, "前奏阶段不该叫醒重绘");
        assert_eq!(wait.as_millis(), 120, "离下一句还远，按空闲档睡");
    }

    /// 没走字也不缺行时按"下一句还有多远"睡，贴着下一句要提前醒。
    #[test]
    fn ticker_sleeps_toward_the_next_line() {
        let (wait, notify) = lyrics_tick_plan(false, false, 10.0, Some(10.04), false);
        assert!(notify, "进入下一句窗口要叫醒");
        assert!(
            wait <= std::time::Duration::from_millis(8),
            "贴着下一句时最多睡 8ms"
        );
    }

    /// 只有"有逐字轴且还没走到行尾"才算需要 60fps。
    ///
    /// 无逐字轴的歌整行瞬间全亮，没有任何动画；逐字行走满之后也只是停在原地
    /// 等下一句。这两种情况按 60fps 重绘纯属空转（实测能白占近半个核）。
    #[test]
    fn only_word_timeline_lines_need_high_fps() {
        let timed = line(10.0, 12.0, true);
        // 前奏阶段：第一句还没开始。`lyrics_active` 会回退到 0，
        // 若只判上界就会让前奏也按 60fps 空转（画面完全不变）。
        assert!(!line_undergoing_reveal(&timed, 5.0), "第一句开始前不该高频");
        assert!(line_undergoing_reveal(&timed, 11.0), "走字进行中应高频");
        assert!(!line_undergoing_reveal(&timed, 12.0), "走满后不必高频");
        assert!(!line_undergoing_reveal(&timed, 13.0));

        let plain = line(10.0, 10.0, false);
        assert!(!line_undergoing_reveal(&plain, 10.0), "无逐字轴没有动画");
        assert!(!line_undergoing_reveal(&plain, 11.0));
    }

    /// 进入下一句窗口必须 notify，否则位置不更新会一直空转。
    #[test]
    fn notify_once_the_next_line_window_opens() {
        // 距下一句 0.3s：还没进窗口，安静等待。
        assert!(!lyrics_near_next_line(10.0, Some(10.3)));
        // 距下一句 0.05s：已进窗口，必须 notify 让渲染刷新位置/当前行。
        assert!(lyrics_near_next_line(10.0, Some(10.05)));
        // 刚好在安全提前量上也算（边界闭合）。
        assert!(lyrics_near_next_line(10.0, Some(10.1)));
        // 没有下一句：不需要为了切句而 notify。
        assert!(!lyrics_near_next_line(10.0, None));
    }

    /// 空闲等待朝「下一句开始」对齐，并夹在 8~120ms 之间。
    #[test]
    fn idle_wait_sleeps_until_next_line() {
        // 距离下一句还很久：按上限 120ms 醒一次（保证状态变化能被及时看到）。
        assert_eq!(lyrics_idle_wait(10.0, Some(99.0)).as_millis(), 120);
        // 距下一句 0.3s：扣掉安全提前量后仍超过上限。
        assert_eq!(lyrics_idle_wait(10.0, Some(10.3)).as_millis(), 120);
        // 距下一句 0.15s：扣掉 0.1s 安全量后剩 50ms。
        assert_eq!(lyrics_idle_wait(10.0, Some(10.15)).as_millis(), 50);
        // 下一句马上到：不能退化成 0（否则会在毫秒级空转）。
        assert!(lyrics_idle_wait(10.0, Some(10.0001)).as_millis() >= 8);
        // 没有下一句（最后一行唱完）：走满档等待。
        assert_eq!(lyrics_idle_wait(10.0, None).as_millis(), 120);
        // 边界：下一句等于当前（脏数据）时不能睡 0。
        assert_eq!(lyrics_idle_wait(10.0, Some(10.0)).as_millis(), 120);
    }

    #[test]
    fn ease_starts_at_zero_and_ends_at_one() {
        assert!((lyrics_scroll_ease(0.0) - 0.0).abs() < 1e-6);
        assert!((lyrics_scroll_ease(1.0) - 1.0).abs() < 1e-6);
    }

    /// 缓出：前半程走完一半以上，收尾变慢。
    #[test]
    fn ease_front_loads_the_motion() {
        assert!(
            lyrics_scroll_ease(0.5) > 0.5,
            "0.5 处应已过半，实际 {}",
            lyrics_scroll_ease(0.5)
        );
    }

    /// 起步不能太猛：首帧位移占比过高会让动画看起来像"弹"过去。
    ///
    /// 旧的 `1-(1-t)^3` 在 60fps / 17 帧下首帧就吃掉 17.6%（峰均比 2.82），
    /// 这是"不够丝滑"的直接观感来源之一。
    #[test]
    fn ease_does_not_jump_on_the_first_frame() {
        const FRAMES: usize = 17;
        let first = lyrics_scroll_ease(1.0 / FRAMES as f32);
        assert!(first < 0.13, "首帧位移占比 {} 过大，会显得像弹出", first);
    }

    /// 全程单调递增，不能回弹（回弹会看到歌词"抽一下"）。
    #[test]
    fn ease_is_monotonic() {
        let mut prev = -1.0;
        for i in 0..=100 {
            let value = lyrics_scroll_ease(i as f32 / 100.0);
            assert!(value >= prev, "t={} 处倒退：{} -> {}", i, prev, value);
            prev = value;
        }
    }

    /// 越界输入要夹住，避免进度算飞导致歌词滚出可视区。
    #[test]
    fn ease_clamps_out_of_range_input() {
        assert!((lyrics_scroll_ease(-0.5) - 0.0).abs() < 1e-6);
        assert!((lyrics_scroll_ease(2.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn lyrics_status_key_matches_kind() {
        for kind in [
            LyricsKind::Instrumental,
            LyricsKind::Empty,
            LyricsKind::Lines,
        ] {
            // 穷尽 match：新增 LyricsKind 变体时这里会编译失败，提醒补进上面和英文词典。
            let expected = match kind {
                LyricsKind::Instrumental => "「{}」是纯音乐，没有歌词",
                LyricsKind::Empty => "「{}」没有可用歌词",
                LyricsKind::Lines => "「{}」歌词已加载",
            };
            let key = lyrics_status_key(kind);
            assert_eq!(key, expected);
            let english = crate::ui::i18n::Language::English.text(key);
            assert_ne!(english, key, "{key} 缺英文词典条目");
            assert_eq!(
                english.matches("{}").count(),
                key.matches("{}").count(),
                "{key} 的英文占位符个数对不上"
            );
        }
    }
}

#[cfg(test)]
mod scene_modes_gate_tests {
    use super::source_guard::body_of;
    use super::*;

    /// 失败终态挡住的是自动重发，不是用户点的重试（#213）。
    #[test]
    fn failed_modes_state_blocks_only_automatic_reload() {
        assert!(should_auto_load_scene_page(
            true,
            false,
            SceneModesState::Idle
        ));
        assert!(
            !should_auto_load_scene_page(true, false, SceneModesState::Failed),
            "失败终态还在时进页面不能再自动打请求"
        );
        assert!(
            !should_auto_load_scene_page(false, false, SceneModesState::Idle),
            "探索卡已经有数据就不用再走首屏加载"
        );
        assert!(
            !should_auto_load_scene_page(true, true, SceneModesState::Idle),
            "探索卡请求在飞时不要叠加"
        );
    }

    /// 进页要不要出网：没内容必出；有内容只看过期；请求在飞或失败过都不重发（#394）。
    #[test]
    fn refresh_only_when_missing_or_stale() {
        let now = SystemTime::now();
        let ttl = sodam_core::scene_cache::SCENE_MODES_TTL;
        let fresh = now.checked_sub(ttl / 2).unwrap();
        let stale = now
            .checked_sub(ttl + std::time::Duration::from_secs(60))
            .unwrap();

        assert!(
            should_refresh_scene_modes(SceneModesState::Idle, false, None, now),
            "手上什么都没有，必须出网"
        );
        assert!(
            !should_refresh_scene_modes(SceneModesState::Idle, false, Some(fresh), now),
            "快照还新鲜，不该打签名请求"
        );
        assert!(
            should_refresh_scene_modes(SceneModesState::Ready, false, Some(stale), now),
            "过期了要后台换新，但显示照旧"
        );
        assert!(
            !should_refresh_scene_modes(SceneModesState::Loading, false, Some(stale), now),
            "请求在飞时不叠加"
        );
        assert!(
            !should_refresh_scene_modes(SceneModesState::Failed, false, None, now),
            "失败终态等用户点重试"
        );
        assert!(
            !should_refresh_scene_modes(SceneModesState::Ready, true, Some(stale), now),
            "换新失败过，本次会话不再自动重发"
        );
    }

    /// 重试按钮只重发模式：不追加探索卡，也不复用「没有更多探索歌单」的文案。
    ///
    /// gpui 的 `Context` 没法离线构造，这里按仓库既有做法（#55）用源码约束代替运行时断言。
    #[test]
    fn retrying_modes_does_not_append_scene_cards() {
        let source = include_str!("app_actions.rs");
        let body = body_of(source, "pub fn retry_scene_modes");

        assert!(
            body.contains("start_scene_modes_request(true"),
            "重试只发模式请求"
        );
        assert!(
            !body.contains("start_scene_cards_request"),
            "重试不该顺手读探索卡"
        );
        assert!(
            !body.contains("没有更多探索歌单"),
            "重试不该复用「加载更多」的文案"
        );
    }

    /// 模式结果不等探索卡：两条请求各自落回，互不阻塞（#213）。
    #[test]
    fn mode_result_does_not_wait_for_the_cards_request() {
        let source = include_str!("app_actions.rs");
        let modes = body_of(source, "fn start_scene_modes_request");
        assert!(
            !modes.contains("scene_discover_cards"),
            "模式请求不该把探索卡串在同一条后台任务里"
        );

        let cards = body_of(source, "fn start_scene_cards_request");
        assert!(
            !cards.contains("scene_modes("),
            "探索卡请求不该写常用模式的状态"
        );
        assert!(!cards.contains("scene_modes_state"), "探索卡请求只动探索卡");
    }

    /// 快照在进页之前就读进内存，进页那一步不再读盘（#394 第二版）。
    #[test]
    fn snapshot_is_loaded_before_the_page_opens() {
        let source = include_str!("app_actions.rs");
        let preload = body_of(source, "fn preload_scene_modes");
        assert!(
            preload.contains("scene_cache::load_scene_modes"),
            "快照读盘要收在启动 / 登录后的预加载里"
        );
        assert!(
            preload.contains("scene_modes_login_key()"),
            "读快照要用本地就能算出的登录身份，别等账号信息回来"
        );
        assert!(
            preload.contains("SceneModesOrigin::Server"),
            "已经拿到这次的服务端结果就别用旧快照盖回去"
        );
        assert!(
            preload.contains("scene_modes_preload_seq != preload_seq"),
            "回调按读盘代数认领：清缓存 / 换号之后，排在前面的读盘不能再装回来"
        );
        let reset = body_of(source, "fn reset_scene_state");
        assert!(
            reset.contains("scene_modes_preload_pending = false"),
            "换号 / 登出要把读盘的 pending 清掉，不然进页永远不出网"
        );

        let request = body_of(source, "fn start_scene_modes_request");
        assert!(
            !request.contains("scene_cache::load_scene_modes"),
            "进页时不再读盘，首帧直接用手上的列表"
        );
        let needs = body_of(source, "fn scene_modes_needs_request");
        assert!(
            needs.contains("scene_modes_preload_pending"),
            "快照还在读盘时进页不该先出网，免得把「还没读到」当成「没有」"
        );
        assert!(
            request.contains("show_scene_modes_seed"),
            "真没缓存时才亮本地两格"
        );
        assert!(
            !request.contains("sodam_core::library::scene_modes("),
            "出网那一步单独收在 spawn_scene_modes_request 里"
        );
    }

    /// 清空缓存后要接着判一次要不要出网。
    #[test]
    fn the_cache_clear_path_hands_the_decision_over() {
        let source = include_str!("app_actions.rs");
        let clear = body_of(source, "fn clear_cache");
        assert!(
            clear.contains("resume_scene_modes_after_cache_clear"),
            "盘上快照删了没人接手，页面会停在两格上"
        );
    }

    /// 快照按登录身份分文件，登出只清离开的那一份（#394）。
    #[test]
    fn snapshots_are_login_scoped_and_removed_on_logout() {
        let source = include_str!("app_actions.rs");

        let read = body_of(source, "fn preload_scene_modes");
        assert!(
            !read.contains("self.account"),
            "账号 id 要等签名请求回来才知道，不能拿来当快照的键"
        );

        let clear = body_of(source, "fn clear_identity_state");
        assert!(
            clear.contains("remove_scene_modes_for(&departing_login)"),
            "清快照要用离开的那个身份算键，只清自己那一份"
        );
        assert!(
            clear.contains("scene_cache::remove_scene_modes_for"),
            "登出要把旧身份的模式快照清干净"
        );
        assert!(
            !clear.contains("scene_cache::remove_all_scene_modes"),
            "按整目录清会带走别的账号刚写的快照"
        );
    }

    /// 没缓存时先亮的就这两格：熟悉、新鲜，都是本地模式（#394）。
    #[test]
    fn the_seed_is_the_two_local_modes() {
        let modes = sodam_core::library::scene_modes_seed();
        let kinds: Vec<&str> = modes
            .iter()
            .map(|scene| scene.sub_queue_type.as_str())
            .collect();
        assert_eq!(kinds, ["familiar", "fresh"]);
        assert!(modes.iter().all(SceneItem::is_local_seed));
    }

    /// 只有本地两格时刷新失败要记失败终态（挡住自动重发），有真内容只提示（#394）。
    #[test]
    fn a_failed_refresh_only_ends_the_session_for_seeds() {
        assert_eq!(
            state_after_failed_refresh(SceneModesOrigin::Seed),
            SceneModesState::Failed
        );
        for origin in [SceneModesOrigin::Snapshot, SceneModesOrigin::Server] {
            assert_eq!(
                state_after_failed_refresh(origin),
                SceneModesState::Ready,
                "{origin:?} 是真内容，失败只提示，不进终态"
            );
        }
    }
}

/// 装载回调对换队认领的使用：票还在才落账，被推走整份丢掉。
///
/// 源码守卫只能证明「`queue.replace` 写在认领后面」，证明不了「认领失败真的
/// 不落账」——那条控制流只有真跑回调落账体才压得住。三条装载路径的落账体
/// 已经搬进 `recommendation_load_settled` / `scene_radio_load_settled` /
/// `scene_playlist_load_settled`，这里在 `TestAppContext` 里真跑它们。
///
/// fixture 的前提：`Root` 一出生就是未登录（构造期发不出账户 / 收藏 /
/// 推荐请求）、签名器不可达（teardown flush 的在飞请求被挡在签名一步）、
/// 配置与缓存读写全在临时沙箱。前提由 ctor 与 `write_sandbox_config`
/// 落实，防线由 `fixture_defenses_are_in_place` 断言守着。
///
/// 底下的滑条拖动几条用例也借这里的 `open_root` 造沙箱 Root（每条用例各造一个，不共享状态）。
#[cfg(test)]
mod queue_switch_callback_tests {
    use super::source_guard::block_on;
    use super::*;
    use ctor::ctor;
    use gpui::{AppContext, TestAppContext};

    /// 测试沙箱目录：ctor 建它，写 config.json 和 `SODAM_CONFIG_PATH`
    /// 都从这里取，防止改一处漏一处。
    fn sandbox_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sodam-test-config-{}", std::process::id()))
    }

    /// 环境操作全部集中在 ctor：测试线程起来之前，全进程没有并发读者，
    /// 这是唯一能安全改环境的时刻。
    ///
    /// 名单是会改登录身份、签名器、设备指纹和构造期开关的键，不做前缀扫描
    /// （扫描要收集整个环境，把改动面放大；有新键走名单补一行）。
    /// `SODAM_QUALITY` / `SODAM_VOLUME` 构造期也读，但只影响初始音质 / 音量，
    /// 与零出网防线无关，故意留在名单外。
    /// 沙箱建不出来（磁盘满等）就 panic：与其让用例写进真实配置，不如直接崩。
    #[ctor(unsafe)]
    fn point_test_env_at_the_sandbox() {
        let dir = sandbox_dir();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建立测试沙箱目录");
        std::env::set_var("SODAM_CONFIG_PATH", dir.join("config.json"));
        std::env::set_var("SODAM_CACHE_DIR", dir.join("cache"));
        for key in [
            "SODA_COOKIE",
            "QISHUI_SIGNER_URL",
            "QISHUI_SIGNER_TOKEN",
            "SODA_FP",
            "SODA_DEVICE_ID",
            "SODA_IID",
            "SODA_LOGIN_DEVICE_ID",
            "SODA_LOGIN_INSTALL_ID",
            "SODAM_QUERY",
            "SODAM_NAV",
            "SODAM_LYRICS_DEMO",
            "SODAM_SCROLL_TEST",
            "SODAM_AUTOLOGIN",
            "SODAM_AUTOPLAY",
            "SODAM_RACE_TEST",
            "SODAM_JUMP_TEST",
            "SODAM_POPUP",
        ] {
            std::env::remove_var(key);
        }
    }

    /// 在首个用例构造 `Root` 之前写沙箱 config.json。
    ///
    /// config.json 的内容在首个用例里写；ctor 里只建目录、改环境。
    /// Windows 上 ctor 里加 `fs::write` 后出现过进程收尾崩溃
    /// （`STATUS_ACCESS_VIOLATION`），原因没查实，写盘因此挪走。
    ///
    /// config.json 写死签名器不可达、不留 Cookie，`Root::new` 读它之后
    /// 就是「未登录 + 签名器不通」。写不进去（磁盘满等）就 panic：与其让
    /// 用例读真实配置，不如直接崩。
    fn write_sandbox_config() {
        static DONE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        DONE.get_or_init(|| {
            let dir = sandbox_dir();
            std::fs::write(
                dir.join("config.json"),
                r#"{"signer_url": "http://127.0.0.1:1", "cookie": ""}"#,
            )
            .expect("写入沙箱配置");
        });
    }

    fn open_root(cx: &mut TestAppContext) -> gpui::Entity<Root> {
        write_sandbox_config();
        let _theme = theme::theme_lock();
        // 不接真实音频设备：Windows 上 cpal 的 COM 初始化/析构撞车会让整个测试
        // 进程崩掉（STATUS_ACCESS_VIOLATION）。生产构造走 `Root::new`。
        let root = cx.new(|cx| {
            Root::build(
                cx,
                Settings::config_path(),
                sodam_core::audio::PlaybackEngine::with_no_device,
            )
        });
        // 构造根视图会按窗口外观把全局主题写掉（生产行为），而 theme.rs 的测试
        // 读的就是这个全局——构造完立刻恢复进程默认值，别让并行的 theme 用例
        // 撞上被改掉的全局。
        theme::set_theme(ThemeKind::Dark);
        root
    }

    /// 清掉构建时可能注入的样张模式歌词状态（环境变量或 debug 构建的临时文件），让用例从空歌词状态起跑。
    fn reset_lyrics_state(root: &mut Root) {
        root.lyrics = Arc::new(Vec::new());
        root.lyrics_kind = LyricsKind::Empty;
        root.lyrics_active = None;
        root.lyrics_error = None;
        root.loading_lyrics = false;
        root.lyrics_demo_position = None;
        root.lyrics_track_id.clear();
    }

    #[gpui::test]
    async fn switching_songs_starts_with_fresh_scroll_state(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            reset_lyrics_state(root);
            root.lyrics_track_id = "old".into();
            root.lyrics = Arc::new(sodam_core::models::parse_lrc("[00:01.00]旧句"));
            root.lyrics_opacity = 1.0;
            root.lyrics_position_seconds = 95.0;
            root.lyrics_scroll
                .set_offset(gpui::point(gpui::px(0.), gpui::px(-300.)));
            root.pause_lyrics_follow();
            root.pending_lyrics_scroll = Some(22);
            root.load_lyrics(track("next"), false, cx);
            assert_eq!(root.lyrics_scroll.offset().y, gpui::px(0.));
            assert_eq!(root.lyrics_position_seconds, 0.0);
            assert!(root.pending_lyrics_scroll.is_none());
            assert!(root.lyrics_user_scroll_until.is_none());
            assert!(root.lyrics.is_empty());
            if !cx.reduce_motion() {
                let outgoing = root.outgoing_lyrics.as_ref().unwrap();
                assert_eq!(outgoing.position, 95.0);
                assert_eq!(outgoing.offset, gpui::px(-300.));
            }
        });
    }

    #[gpui::test]
    async fn back_to_lyrics_loads_current_track(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            reset_lyrics_state(root);
            root.nav = Nav::Artist;
            root.nav_history.push(Nav::Lyrics);
            root.lyrics_track_id = "a".into();
            root.queue.replace(vec![track("b")], 0);
            root.go_back(cx);
            assert_eq!(root.nav, Nav::Lyrics);
            assert_eq!(root.lyrics_track_id, "b");
            assert!(root.loading_lyrics);
            let seq = root.lyrics_request_seq;
            root.reset_playback_for_new_identity();
            assert_ne!(seq, root.lyrics_request_seq);
            assert!(!root.loading_lyrics);
            assert!(root.lyrics_track_id.is_empty());
        });
    }

    #[gpui::test]
    async fn replay_resets_follow_without_reloading_lyrics(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            reset_lyrics_state(root);
            root.nav = Nav::Lyrics;
            root.lyrics_track_id = "a".into();
            root.lyrics = Arc::new(sodam_core::models::parse_lrc("[00:01.00]首句"));
            root.pause_lyrics_follow();
            root.lyrics_position_seconds = 120.0;
            let seq = root.lyrics_request_seq;
            root.start_track_lyrics(&track("a"), cx);
            assert_eq!(root.lyrics_request_seq, seq);
            assert!(root.lyrics_user_scroll_until.is_none());
            assert_eq!(root.lyrics_position_seconds, 0.0);
        });
    }

    #[gpui::test]
    async fn lyrics_ignore_previous_track_and_pending_replay(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _| {
            let mut snap = root.engine.snapshot();
            root.lyrics_track_id = "next".into();
            snap.track_id = "old".into();
            assert!(!root.lyrics_match_snapshot(&snap));
            snap.track_id = "next".into();
            root.pending_track = Some(track("next"));
            root.pending_engine_load = None;
            assert!(!root.lyrics_match_snapshot(&snap));
            root.pending_engine_load = Some(snap.load_seq);
            assert!(root.lyrics_match_snapshot(&snap));
        });
    }

    /// 歌词加载状态机：在途、正常歌词、纯音乐终态都算就绪；空结果不算，就绪时不再发请求。
    #[gpui::test]
    async fn lyrics_ready_state_machine(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            reset_lyrics_state(root);
            root.lyrics_track_id = "a".to_string();
            assert!(!root.lyrics_ready_for("a"), "空歌词不算就绪");
            assert!(!root.lyrics_ready_for("b"), "别的歌不算就绪");

            root.loading_lyrics = true;
            assert!(root.lyrics_ready_for("a"), "请求在途算就绪，不再重复请求");
            let seq = root.lyrics_request_seq;
            root.load_lyrics(track("a"), false, cx);
            assert_eq!(root.lyrics_request_seq, seq);
            assert!(root.loading_lyrics);
            assert!(!root.lyrics_ready_for("b"));

            root.loading_lyrics = false;
            root.lyrics = Arc::new(sodam_core::models::parse_lrc("[00:01.00]真正的歌词"));
            assert!(root.lyrics_ready_for("a"), "正常歌词算就绪");

            root.lyrics = Arc::new(Vec::new());
            root.lyrics_kind = LyricsKind::Instrumental;
            assert!(root.lyrics_ready_for("a"), "纯音乐是已加载终态");
            let seq = root.lyrics_request_seq;
            root.load_lyrics(track("a"), false, cx);
            assert_eq!(root.lyrics_request_seq, seq);
        });
    }

    #[gpui::test]
    async fn search_padding_handles_pointer_selection(cx: &mut TestAppContext) {
        use gpui::{point, px, MouseButton, MouseDownEvent};
        write_sandbox_config();
        let _theme = theme::theme_lock();
        let (root, mut window) = cx.add_window_view(|_, cx| {
            let mut root = Root::build(
                cx,
                Settings::config_path(),
                sodam_core::audio::PlaybackEngine::with_no_device,
            );
            root.nav = Nav::Search;
            root.search_field.set_text("one two");
            root.search_field.set_caret(7);
            root
        });
        theme::set_theme(ThemeKind::Dark);
        window.run_until_parked();
        let bounds = window.update(|_, cx| root.read(cx).search_bounds.get().unwrap());
        let top = point(bounds.origin.x, bounds.origin.y - px(5.0));
        let bottom = point(bounds.origin.x, bounds.bottom() + px(5.0));
        window.simulate_click(top, Default::default());
        window.update(|_, cx| assert_eq!(root.read(cx).search_field.caret(), 0));
        let end = point(bounds.right() - px(2.0), bottom.y);
        window.simulate_mouse_down(top, MouseButton::Left, Default::default());
        window.simulate_mouse_move(end, MouseButton::Left, Default::default());
        window.simulate_mouse_up(end, MouseButton::Left, Default::default());
        window.update(|_, cx| assert_eq!(root.read(cx).search_field.selected_text(), "one two"));
        for (click_count, expected) in [(2, "one"), (3, "one two")] {
            window.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position: bottom,
                click_count,
                ..Default::default()
            });
            window.simulate_mouse_up(bottom, MouseButton::Left, Default::default());
            window.update(|_, cx| assert_eq!(root.read(cx).search_field.selected_text(), expected));
        }
    }

    /// 听歌单时点开发现页，只切页面并加载独立推荐缓存，不打断当前播放。
    #[gpui::test]
    async fn opening_discover_keeps_playing_playlist(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("mine")], 0);
            root.queue_origin = QueueOrigin::Playlist("p".to_string());
            root.playing = true;
            root.nav = Nav::Lyrics;
            root.activate_recommendation(cx);
            assert_eq!(root.nav, Nav::Home);
            assert!(root.playing, "打开发现页不能停播");
            assert_eq!(root.queue.current().unwrap().id, "mine");
            assert!(matches!(root.queue_origin, QueueOrigin::Playlist(_)));
            assert!(!root.loading_recommendation);
        });
    }

    #[gpui::test]
    async fn opening_discover_cancels_pending_playlist_from_another_playlist(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("mine")], 0);
            root.queue_origin = QueueOrigin::Playlist("p".into());
            let seq = root.begin_queue_switch(QueueOrigin::Playlist("q".into()), "Q", cx);
            let nav_seq = root.nav_seq;
            root.activate_recommendation(cx);
            assert!(root.switching_queue.is_none());
            assert_ne!(root.queue_switch_seq, seq);
            root.scene_playlist_load_settled(
                seq,
                nav_seq,
                Nav::Home,
                playlist("q", "Q"),
                Ok(vec![track("late")]),
                cx,
            );
            assert_eq!(root.nav, Nav::Home);
            assert_eq!(root.queue_origin, QueueOrigin::Playlist("p".into()));
            assert_eq!(root.queue.current().unwrap().id, "mine");
        });
    }

    #[gpui::test]
    async fn pending_feed_does_not_mutate_or_restart_the_previous_playlist(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue
                .replace(vec![track("a"), track("b"), track("c")], 0);
            root.queue_origin = QueueOrigin::Playlist("p".into());
            root.queue.mode = PlayMode::Shuffle;
            root.queue.prepare_shuffle_round();
            let upcoming = root.queue.upcoming();
            root.begin_queue_switch(QueueOrigin::FeedMode("fresh".into()), "Fresh", cx);
            let seq = root.play_seq;
            root.toggle_play(cx);
            root.next_track(cx);
            root.prev_track(cx);
            assert_eq!(seq, root.play_seq);
            assert_eq!(root.queue.index(), 0);
            root.activate_recommendation(cx);
            assert_eq!(root.queue.mode, PlayMode::Shuffle);
            assert_eq!(root.queue.upcoming(), upcoming);
        });
    }

    #[gpui::test]
    async fn back_to_discover_invalidates_old_playback_and_playlist_loads(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.nav = Nav::Home;
            root.queue_origin = QueueOrigin::Feed;
            root.queue.replace(vec![track("old")], 0);
            root.pending_track = Some(track("old"));
            root.pending_engine_load = Some(42);
            let play_seq = root.play_seq;
            let ticket = root.begin_queue_switch(QueueOrigin::Playlist("q".into()), "Q", cx);
            assert_ne!(play_seq, root.play_seq);
            assert!(root.pending_engine_load.is_none() && root.pending_track.is_none());
            let nav_seq = root.nav_seq;
            root.go_back(cx);
            root.scene_playlist_load_settled(
                ticket,
                nav_seq,
                Nav::Home,
                playlist("q", "Q"),
                Ok(vec![track("late")]),
                cx,
            );
            assert_eq!(root.nav, Nav::Home);
            assert_eq!(root.queue.current().unwrap().id, "old");
            assert!(root.switching_queue.is_none());
        });
    }

    #[gpui::test]
    async fn promoted_discover_page_survives_a_jump_but_not_another_queue(cx: &mut TestAppContext) {
        for switch_away in [false, true] {
            let root = open_root(cx);
            cx.update_entity(&root, |root, cx| {
                root.nav = Nav::Home;
                root.discover_tracks = Arc::new(vec![track("a"), track("b")]);
                root.discover_source = Some(RecommendationSource::new());
                root.recommendation_error = Some("old failure".into());
                root.loading_more_discover = true;
                root.play_from(root.discover_tracks.as_ref().clone(), 0, cx);
                assert!(root.recommendation_error.is_none());
                let seq = root.recommendation_request_seq;
                root.jump_in_queue(1, cx);
                assert_eq!(seq, root.recommendation_request_seq);
                assert!(root.loading_recommendation);
                if switch_away {
                    root.nav = Nav::Search;
                    root.play_from(vec![track("other")], 0, cx);
                }
                let mut source = RecommendationSource::new();
                source.has_more = false;
                root.finish_discover_page(
                    Ok(sodam_core::library::RecommendedBatch {
                        source: source.clone(),
                        tracks: vec![track("b"), track("c"), track("c")],
                    }),
                    cx,
                );
                assert_eq!(root.discover_tracks.len(), 3);
                assert!(!root.loading_recommendation && !root.loading_more_discover);
                if switch_away {
                    assert_eq!(root.queue.current().unwrap().id, "other");
                    assert_eq!(root.queue.len(), 1);
                    assert!(root.recommendation.is_none());
                } else {
                    assert_eq!(root.queue.current().unwrap().id, "b");
                    assert_eq!(root.queue.len(), 3);
                    assert_eq!(root.recommendation, Some(source));
                }
            });
        }
    }

    #[gpui::test]
    async fn discovery_reset_detaches_old_feed_without_stopping_audio(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _| {
            root.queue.replace(vec![track("old")], 0);
            root.queue_origin = QueueOrigin::Feed;
            root.playing = true;
            root.recommendation = Some(RecommendationSource::new());
            root.discover_tracks = Arc::new(vec![track("stale")]);
            root.discover_source = Some(RecommendationSource::new());
            root.loading_discover = true;
            root.loading_more_discover = true;
            root.discover_error = Some("stale".into());
            let seq = root.discover_request_seq;
            root.reset_scene_state();
            assert_ne!(seq, root.discover_request_seq);
            assert!(!root.live_discover_feed());
            assert!(root.discover_tracks.is_empty() && root.discover_source.is_none());
            assert!(root.recommendation.is_none());
            assert!(
                !root.loading_discover
                    && !root.loading_more_discover
                    && root.discover_error.is_none()
            );
            assert!(root.playing);
            assert_eq!(root.queue.current().unwrap().id, "old");
        });
    }

    #[gpui::test]
    async fn playlist_banner_reopens_without_restarting(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.nav = Nav::Home;
            root.queue.replace(vec![track("a"), track("b")], 1);
            root.queue_origin = QueueOrigin::Playlist("p".into());
            root.playing = true;
            root.lyrics_track_id = "b".into();
            root.lyrics_kind = LyricsKind::Instrumental;
            root.carousel.playlist = Some(sodam_core::library::SceneCard {
                kind: sodam_core::library::SceneCardKind::Playlist,
                inner_block_id: "p".into(),
                playlist: playlist("p", "P"),
                radio: None,
            });
            let seq = root.play_seq;
            root.play_feature(discover::Feature::Playlist, cx);
            assert_eq!(root.nav, Nav::Lyrics);
            assert_eq!(root.queue.index(), 1);
            assert_eq!(root.play_seq, seq);
            assert!(root.switching_queue.is_none() && root.playing);
        });
    }

    #[gpui::test]
    async fn failed_discover_playlist_returns_to_discover(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.nav = Nav::Home;
            let seq = root.begin_queue_switch(QueueOrigin::Playlist("p".into()), "P", cx);
            root.scene_playlist_load_settled(
                seq,
                root.nav_seq,
                Nav::Home,
                playlist("p", "P"),
                Ok(vec![]),
                cx,
            );
            assert_eq!(root.nav, Nav::Home);
            assert!(root.switching_queue.is_none());
        });
    }

    #[gpui::test]
    async fn banner_play_upgrades_pending_preload(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.nav = Nav::Home;
            root.queue.replace(vec![track("a")], 0);
            root.queue_origin = QueueOrigin::Feed;
            root.pending_track = Some(track("a"));
            root.pending_preload = Some((root.play_seq, false));
            root.lyrics_track_id = "a".into();
            root.lyrics_kind = LyricsKind::Instrumental;
            root.play_feature(discover::Feature::Feed, cx);
            assert_eq!(root.pending_preload, Some((root.play_seq, true)));
        });
    }

    /// 发现页复用现有队列，显式打开播放页时再给当前曲目补载歌词。
    #[gpui::test]
    async fn discovery_reuses_feed_until_opening_playback(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("a")], 0);
            root.queue_origin = QueueOrigin::Feed;
            root.nav = Nav::Search;
            reset_lyrics_state(root);
            root.activate_recommendation(cx);
            assert_eq!(root.nav, Nav::Home);
            assert!(!root.loading_recommendation);
            assert_eq!(root.queue.current().unwrap().id, "a");
            root.open_playback(cx);
            assert_eq!(root.nav, Nav::Lyrics);
            assert_eq!(root.lyrics_track_id, "a");
            assert!(root.loading_lyrics, "当前曲目歌词已开始加载");
        });
    }

    /// 服务端一条可用的模式都没给：列表和新鲜度都留着，也不记成网络失败（#394）。
    #[gpui::test]
    async fn a_seed_only_answer_keeps_the_list_without_pushing_freshness(cx: &mut TestAppContext) {
        let root = open_root(cx);
        let planted = SystemTime::now() - std::time::Duration::from_secs(60);
        cx.update_entity(&root, |root, cx| {
            root.install_scene_modes(
                vec![
                    SceneItem::local_seed("熟悉模式", "familiar"),
                    SceneItem {
                        text: "专注".into(),
                        entry_type: "scene_mode".into(),
                        scene_mode_id: 7,
                        sub_queue_type: "focus".into(),
                        cover: String::new(),
                    },
                ],
                SceneModesOrigin::Snapshot,
                Some(planted),
            );
            root.apply_scene_modes(Ok(sodam_core::library::scene_modes_seed()), false, cx);
        });
        cx.update_entity(&root, |root, _| {
            assert_eq!(root.scenes.len(), 2, "快照还在，没被两格种子换掉");
            assert_eq!(root.scenes[1].scene_mode_id, 7);
            assert_eq!(root.scene_modes_origin, SceneModesOrigin::Snapshot);
            assert_eq!(
                root.scene_modes_state,
                SceneModesState::Ready,
                "不算网络失败"
            );
            assert!(!root.scene_modes_refresh_failed, "不该给网络失败的重试");
            assert_eq!(
                root.scene_modes_obtained_at,
                Some(planted),
                "没换成就别推新鲜度"
            );
        });
    }

    /// 清空缓存之后接手判一次：只在这页、且这一轮还没失败过时才发（#394）。
    #[gpui::test]
    async fn clearing_the_cache_resumes_the_mode_decision(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.scenes = Arc::new(sodam_core::library::scene_modes_seed());
            root.scene_modes_origin = SceneModesOrigin::Seed;
            root.scene_modes_state = SceneModesState::Idle;
            root.scene_modes_obtained_at = None;
            root.scene_modes_refresh_failed = false;

            root.nav = Nav::Search;
            root.resume_scene_modes_after_cache_clear(cx);
            assert_eq!(root.scene_modes_state, SceneModesState::Idle, "别的页不动");

            root.nav = Nav::Scenes;
            root.scene_modes_refresh_failed = true;
            root.resume_scene_modes_after_cache_clear(cx);
            assert_eq!(
                root.scene_modes_state,
                SceneModesState::Idle,
                "刚失败过就等用户点重试"
            );

            root.scene_modes_refresh_failed = false;
            root.resume_scene_modes_after_cache_clear(cx);
            assert_eq!(
                root.scene_modes_state,
                SceneModesState::Loading,
                "该发请求了"
            );
        });
    }

    /// 刷新失败时页面上已经能点的内容要留着，状态按手上的内容分流。
    #[gpui::test]
    async fn a_failed_refresh_keeps_the_seed_on_screen(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.scenes = Arc::new(sodam_core::library::scene_modes_seed());
            root.scene_modes_origin = SceneModesOrigin::Seed;
            root.scene_modes_state = SceneModesState::Loading;
            root.apply_scene_modes(Err(anyhow::anyhow!("签名服务不可达")), false, cx);
        });
        cx.update_entity(&root, |root, _| {
            assert_eq!(root.scenes.len(), 2, "失败不该把已经显示的两格种子收走");
            assert!(root.scene_modes_refresh_failed, "页头据此给一颗重试");
            assert_eq!(root.scene_modes_state, SceneModesState::Failed);
        });
    }

    /// 手上有快照时刷新失败：列表留着，状态回 Ready，只留重试标记。
    #[gpui::test]
    async fn a_failed_refresh_keeps_a_snapshot_on_screen(cx: &mut TestAppContext) {
        let root = open_root(cx);
        let snapshot = vec![
            SceneItem::local_seed("熟悉模式", "familiar"),
            SceneItem {
                text: "专注".into(),
                entry_type: "scene_mode".into(),
                scene_mode_id: 7,
                sub_queue_type: "focus".into(),
                cover: String::new(),
            },
        ];
        cx.update_entity(&root, |root, cx| {
            root.install_scene_modes(
                snapshot,
                SceneModesOrigin::Snapshot,
                Some(SystemTime::now()),
            );
            root.apply_scene_modes(Err(anyhow::anyhow!("签名服务不可达")), false, cx);
        });
        cx.update_entity(&root, |root, _| {
            assert_eq!(root.scenes.len(), 2, "快照不能因为一次失败被收走");
            assert_eq!(root.scene_modes_origin, SceneModesOrigin::Snapshot);
            assert!(root.scene_modes_refresh_failed, "页头据此给一颗重试");
            assert_ne!(
                root.scene_modes_state,
                SceneModesState::Failed,
                "有真内容失败只提示，不记失败终态"
            );
        });
    }

    /// 点登出就先记一笔退出账：落盘还没回来时，退出闸门也得看得见。
    ///
    /// 只在落盘回调里记的话，「点完登出立刻退」会从缝里漏掉，旧身份的快照留在盘上。
    #[gpui::test]
    async fn logout_books_the_quit_wait_before_the_save_returns(cx: &mut TestAppContext) {
        let root = open_root(cx);
        let pending = cx.update_entity(&root, |root, cx| {
            root.logout(cx);
            root.scene_cleanup_pending.clone()
        });
        assert!(
            pending.load(Ordering::Acquire) > 0,
            "落盘还没回来就得记上这一笔，否则点完立刻退会漏删旧身份的缓存"
        );
        assert!(
            cx.update_entity(&root, |root, _| root.logout_in_flight),
            "点登出要进排队态"
        );
    }

    /// 等音频线程把音量命令取走（快照是异步更新的），最多等两秒。
    fn engine_volume_follows_settings(root: &Root) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if (root.engine.snapshot().volume - root.settings.volume).abs() < 1e-6 {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn status_text(root: &Root) -> Option<String> {
        root.status_line
            .visible(std::time::Instant::now())
            .map(str::to_string)
    }

    fn rock_eq() -> sodam_core::eq::EqSettings {
        let mut eq = sodam_core::eq::EqSettings::default();
        assert!(eq.select_builtin("rock").is_some());
        eq
    }

    #[gpui::test]
    async fn eq_toggle_keeps_curve_and_preset(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            let mut eq = rock_eq();
            eq.enabled = false;
            root.settings.eq = eq;
            root.set_eq_enabled(true, cx);
            assert!(root.settings.eq.enabled);
            assert_eq!(root.settings.eq.preset, "rock");
            assert_eq!(
                root.settings.eq.bands,
                sodam_core::eq::builtin_preset("rock").unwrap().bands
            );
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(status_text(root).as_deref(), Some("已开启均衡器"));

            root.set_eq_enabled(false, cx);
            assert!(!root.settings.eq.enabled);
            assert_eq!(root.settings.eq.preset, "rock", "关闭只改开关，保留预设");
            assert_eq!(
                root.settings.eq.bands,
                sodam_core::eq::builtin_preset("rock").unwrap().bands,
                "关闭只改开关，保留曲线"
            );
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已关闭均衡器（曲线保留）")
            );
        });
    }

    #[gpui::test]
    async fn eq_builtin_chips_auto_enable_including_flat(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            root.settings.eq = sodam_core::eq::EqSettings::default();
            root.select_eq_builtin("flat", cx);
            assert!(root.settings.eq.enabled, "平直 chip 也要自动开启");
            assert_eq!(root.settings.eq.preset, "flat");
            assert!(root.settings.eq.bands.is_all_zero());
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已开启均衡器并切换到预设：平直")
            );

            root.settings.eq = sodam_core::eq::EqSettings::default();
            root.select_eq_builtin("rock", cx);
            assert!(root.settings.eq.enabled);
            assert_eq!(root.settings.eq.preset, "rock");
            assert_eq!(
                root.settings.eq.bands,
                sodam_core::eq::builtin_preset("rock").unwrap().bands
            );
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已开启均衡器并切换到预设：摇滚")
            );

            root.select_eq_builtin("pop", cx);
            assert_eq!(root.settings.eq.preset, "pop");
            assert_eq!(status_text(root).as_deref(), Some("已切换到预设：流行"));

            root.settings.eq.preset = "custom".to_string();
            root.select_eq_builtin("jazz", cx);
            assert_eq!(root.settings.eq.preset, "jazz");
            assert_eq!(
                status_text(root).as_deref(),
                Some("已切换到预设：爵士（未保存的修改已丢弃）")
            );

            root.settings.eq.enabled = false;
            root.settings.eq.preset = "custom".to_string();
            root.select_eq_builtin("electronic", cx);
            assert!(root.settings.eq.enabled);
            assert_eq!(root.settings.eq.preset, "electronic");
            assert_eq!(
                status_text(root).as_deref(),
                Some("已开启均衡器并切换到预设：电子（未保存的修改已丢弃）")
            );
        });
    }

    #[gpui::test]
    async fn eq_reset_flat_keeps_switch_and_custom_presets(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            let custom = sodam_core::eq::CustomPreset {
                id: 1,
                name: None,
                bands: sodam_core::eq::BandGains([
                    1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                ]),
            };
            let mut eq = rock_eq();
            eq.enabled = true;
            eq.custom_presets = vec![custom.clone()];
            eq.next_custom_id = 2;
            root.settings.eq = eq;
            root.reset_eq_flat(cx);
            assert_eq!(root.settings.eq.preset, "flat");
            assert!(root.settings.eq.bands.is_all_zero());
            assert!(root.settings.eq.enabled, "恢复平直保留开关");
            assert_eq!(
                root.settings.eq.custom_presets,
                vec![custom],
                "恢复平直保留自定义预设"
            );
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(status_text(root).as_deref(), Some("已恢复平直"));

            root.reset_eq_flat(cx);
            assert_eq!(status_text(root).as_deref(), Some("当前已是平直"));

            let mut eq = rock_eq();
            eq.enabled = false;
            root.settings.eq = eq;
            root.reset_eq_flat(cx);
            assert!(!root.settings.eq.enabled, "关闭态恢复平直仍保持关闭");
            assert_eq!(root.settings.eq.preset, "flat");
            assert!(root.settings.eq.bands.is_all_zero());
            assert_eq!(
                status_text(root).as_deref(),
                Some("已恢复平直（均衡器仍关闭）")
            );
        });
    }

    #[gpui::test]
    async fn eq_save_custom_creates_new_preset_and_status(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            let mut eq = rock_eq();
            eq.enabled = false;
            root.settings.eq = eq;
            root.save_eq_custom(cx);
            assert_eq!(root.settings.eq.custom_presets.len(), 1);
            assert_eq!(root.settings.eq.custom_presets[0].id, 1);
            assert_eq!(root.settings.eq.custom_presets[0].name, None);
            assert_eq!(
                root.settings.eq.custom_presets[0].bands,
                sodam_core::eq::builtin_preset("rock").unwrap().bands
            );
            assert_eq!(root.settings.eq.preset, "custom:1");
            assert!(!root.settings.eq.enabled, "保存不改开关");
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已保存自定义预设：自定义预设 1")
            );

            root.save_eq_custom(cx);
            assert_eq!(root.settings.eq.custom_presets.len(), 2);
            assert_eq!(root.settings.eq.preset, "custom:2");
            assert_eq!(
                status_text(root).as_deref(),
                Some("已另存为自定义预设：自定义预设 2")
            );

            root.settings.eq.bands = sodam_core::eq::BandGains::default();
            root.settings.eq.preset = "custom".to_string();
            root.save_eq_custom(cx);
            assert_eq!(root.settings.eq.custom_presets.len(), 3);
            assert_eq!(root.settings.eq.custom_presets[2].id, 3);
            assert!(root.settings.eq.custom_presets[2].bands.is_all_zero());
            assert_eq!(
                status_text(root).as_deref(),
                Some("已保存自定义预设：自定义预设 3"),
                "平直曲线也能保存"
            );

            root.language = Language::English;
            root.settings.eq.preset = "custom".to_string();
            root.save_eq_custom(cx);
            assert_eq!(
                status_text(root).as_deref(),
                Some("Saved custom preset: Custom preset 4")
            );
        });
    }

    #[gpui::test]
    async fn eq_select_custom_enables_and_reports_status(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            let rock = sodam_core::eq::builtin_preset("rock").unwrap().bands;
            let flat = sodam_core::eq::BandGains::default();
            root.settings.eq = sodam_core::eq::EqSettings {
                enabled: false,
                preset: "flat".to_string(),
                bands: flat,
                custom_presets: vec![
                    sodam_core::eq::CustomPreset {
                        id: 1,
                        name: None,
                        bands: rock,
                    },
                    sodam_core::eq::CustomPreset {
                        id: 2,
                        name: Some("我的曲线".to_string()),
                        bands: flat,
                    },
                ],
                next_custom_id: 3,
            };
            root.select_eq_custom(1, cx);
            assert!(root.settings.eq.enabled, "设为当前自动开启");
            assert_eq!(root.settings.eq.preset, "custom:1");
            assert_eq!(root.settings.eq.bands, rock);
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已开启均衡器并切换到预设：自定义预设 1")
            );

            root.select_eq_custom(2, cx);
            assert_eq!(root.settings.eq.preset, "custom:2");
            assert_eq!(
                status_text(root).as_deref(),
                Some("已切换到预设：我的曲线"),
                "自定义名原样显示"
            );

            root.settings.eq.preset = "custom".to_string();
            root.select_eq_custom(1, cx);
            assert_eq!(
                status_text(root).as_deref(),
                Some("已切换到预设：自定义预设 1（未保存的修改已丢弃）")
            );

            root.settings.eq.enabled = false;
            root.settings.eq.preset = "custom".to_string();
            root.select_eq_custom(2, cx);
            assert!(root.settings.eq.enabled);
            assert_eq!(
                status_text(root).as_deref(),
                Some("已开启均衡器并切换到预设：我的曲线（未保存的修改已丢弃）")
            );

            let before = root.settings.eq.clone();
            root.select_eq_custom(99, cx);
            assert_eq!(root.settings.eq, before, "不存在的自定义预设不改状态");
        });
    }

    #[gpui::test]
    async fn eq_delete_custom_fallbacks_and_status(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            let nonzero =
                sodam_core::eq::BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            let zero = sodam_core::eq::BandGains::default();
            root.settings.eq = sodam_core::eq::EqSettings {
                enabled: true,
                preset: "custom:1".to_string(),
                bands: nonzero,
                custom_presets: vec![
                    sodam_core::eq::CustomPreset {
                        id: 1,
                        name: None,
                        bands: nonzero,
                    },
                    sodam_core::eq::CustomPreset {
                        id: 2,
                        name: Some("平直收藏".to_string()),
                        bands: zero,
                    },
                    sodam_core::eq::CustomPreset {
                        id: 3,
                        name: None,
                        bands: nonzero,
                    },
                ],
                next_custom_id: 4,
            };
            root.engine.set_eq(&root.settings.eq);

            root.delete_eq_custom(1, cx);
            assert_eq!(
                root.settings.eq.preset, "custom",
                "删当前非全零回 custom，chips 行显示「自定义（未保存）」pill"
            );
            assert!(
                crate::ui::eq::shows_unsaved_custom_pill(&root.settings.eq),
                "删当前非全零后 chips 行显示「自定义（未保存）」pill"
            );
            assert_eq!(root.settings.eq.bands, nonzero, "曲线保留");
            assert!(root.settings.eq.enabled, "删除不改开关");
            assert_eq!(root.settings.eq.custom_presets.len(), 2);
            assert_eq!(root.settings.eq.next_custom_id, 4, "next_custom_id 不降");
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已删除自定义预设：自定义预设 1；曲线保留")
            );

            root.settings.eq.preset = "custom:2".to_string();
            root.settings.eq.bands = zero;
            root.delete_eq_custom(2, cx);
            assert_eq!(root.settings.eq.preset, "flat", "删当前全零回 flat");
            assert!(root.settings.eq.bands.is_all_zero());
            assert!(
                !crate::ui::eq::shows_unsaved_custom_pill(&root.settings.eq),
                "回平直后不显示未保存 pill"
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已删除自定义预设：平直收藏；已恢复平直")
            );

            root.settings
                .eq
                .custom_presets
                .push(sodam_core::eq::CustomPreset {
                    id: 4,
                    name: Some("含非法值".to_string()),
                    bands: zero,
                });
            root.settings.eq.preset = "custom:4".to_string();
            root.settings.eq.bands =
                sodam_core::eq::BandGains([f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            root.delete_eq_custom(4, cx);
            assert_eq!(
                root.settings.eq.preset, "flat",
                "非有限值不算增益，删除当前回 flat"
            );
            assert_eq!(
                status_text(root).as_deref(),
                Some("已删除自定义预设：含非法值；已恢复平直")
            );
            assert!(root.settings.eq.bands.is_all_zero(), "回平直后 bands 归零");

            root.delete_eq_custom(3, cx);
            assert_eq!(root.settings.eq.preset, "flat", "删非当前不改 preset");
            assert_eq!(
                status_text(root).as_deref(),
                Some("已删除自定义预设：自定义预设 3")
            );
            assert!(root.settings.eq.custom_presets.is_empty());

            let before = root.settings.eq.clone();
            root.delete_eq_custom(99, cx);
            assert_eq!(root.settings.eq, before, "删不存在无操作");
        });
    }

    #[gpui::test]
    async fn eq_save_custom_limits_and_exhausted_status(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.language = Language::Chinese;
            let mut eq = sodam_core::eq::EqSettings::default();
            for _ in 0..sodam_core::eq::MAX_CUSTOM_PRESETS {
                assert!(eq.save_custom().is_some());
            }
            eq.preset = "custom".to_string();
            let next_before = eq.next_custom_id;
            root.settings.eq = eq;
            root.save_eq_custom(cx);
            assert_eq!(
                root.settings.eq.custom_presets.len(),
                sodam_core::eq::MAX_CUSTOM_PRESETS
            );
            assert_eq!(
                root.settings.eq.next_custom_id, next_before,
                "满 20 条不消耗编号"
            );
            assert_eq!(root.settings.eq.preset, "custom");
            assert_eq!(
                status_text(root).as_deref(),
                Some("最多保存 20 个自定义预设；删掉一个再保存")
            );

            let mut exhausted = sodam_core::eq::EqSettings {
                next_custom_id: u32::MAX,
                ..sodam_core::eq::EqSettings::default()
            };
            assert_eq!(exhausted.save_custom(), Some(u32::MAX));
            exhausted.preset = "custom".to_string();
            root.settings.eq = exhausted;
            root.save_eq_custom(cx);
            assert_eq!(root.settings.eq.custom_presets.len(), 1);
            assert_eq!(root.settings.eq.preset, "custom");
            assert_eq!(
                status_text(root).as_deref(),
                Some("自定义预设编号已用尽，无法再保存")
            );

            let mut both = sodam_core::eq::EqSettings::default();
            for _ in 0..sodam_core::eq::MAX_CUSTOM_PRESETS {
                assert!(both.save_custom().is_some());
            }
            both.next_custom_id = u32::MAX;
            both.custom_presets[0].id = u32::MAX;
            both.preset = "custom".to_string();
            root.settings.eq = both;
            root.save_eq_custom(cx);
            assert_eq!(
                status_text(root).as_deref(),
                Some("最多保存 20 个自定义预设；删掉一个再保存"),
                "先检查 20 条上限，再检查编号耗尽"
            );
        });
    }

    #[gpui::test]
    async fn eq_custom_list_toggle_flips_expanded(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            assert!(!root.eq_custom_list_expanded, "默认收起");
            root.toggle_eq_custom_list(cx);
            assert!(root.eq_custom_list_expanded);
            root.toggle_eq_custom_list(cx);
            assert!(!root.eq_custom_list_expanded);
        });
    }

    #[gpui::test]
    async fn apply_external_settings_normalizes_and_syncs_eq(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let mut incoming = root.settings.clone();
            incoming.eq = sodam_core::eq::EqSettings {
                enabled: true,
                preset: "ROCK".to_string(),
                bands: sodam_core::eq::BandGains([0.0; 10]),
                ..Default::default()
            };
            root.apply_external_settings(incoming, cx);
            assert_eq!(root.settings.eq.preset, "rock");
            assert_eq!(
                root.settings.eq.bands,
                sodam_core::eq::builtin_preset("rock").unwrap().bands
            );
            assert!(root.settings.eq.enabled);
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
        });
    }

    #[gpui::test]
    async fn root_build_pushes_saved_eq_to_engine(cx: &mut TestAppContext) {
        let dir = sandbox_dir().join("eq-build-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"signer_url":"http://127.0.0.1:1","cookie":"","eq":{"enabled":true,"preset":"rock","bands":[0,0,0,0,0,0,0,0,0,0]}}"#,
        )
        .unwrap();
        let root = {
            let _theme = theme::theme_lock();
            let root = cx
                .new(|cx| Root::build(cx, path, sodam_core::audio::PlaybackEngine::with_no_device));
            theme::set_theme(ThemeKind::Dark);
            root
        };
        cx.update_entity(&root, |root, _cx| {
            let (enabled, gains) = root.engine.eq_control_params();
            assert!(enabled, "启动时要把 enabled 推给引擎");
            assert_eq!(
                gains,
                sodam_core::eq::builtin_preset("rock").unwrap().bands.0,
                "启动时要把归一后的曲线推给引擎"
            );
            assert_eq!(root.settings.eq.preset, "rock");
        });
        drop(root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    async fn eq_drag_ignores_disabled_and_out_of_canvas_presses(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            root.settings.eq = sodam_core::eq::EqSettings::default();
            root.begin_eq_drag(150.0, 190.0);
            assert!(!root.eq_drag.scrubbing(), "关闭态不可拖");
            assert_eq!(root.eq_drag_band, None);

            root.settings.eq.enabled = true;
            root.begin_eq_drag(-1.0, 190.0);
            assert!(!root.eq_drag.scrubbing(), "x 出画布左边忽略");
            root.begin_eq_drag(301.0, 190.0);
            assert!(!root.eq_drag.scrubbing(), "x 出画布右边忽略");
            assert_eq!(root.eq_drag_band, None);
        });
    }

    #[gpui::test]
    async fn eq_drag_maps_press_locks_band_and_clamps_edges(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            let top = 100.0;
            let height = 180.0;
            slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
            enable_rock_eq(root);

            let y_plus_3_5 = crate::ui::eq::y_for_gain(3.5, top, height);
            root.begin_eq_drag(150.0, y_plus_3_5);
            assert!(root.eq_drag.scrubbing(), "按下即开始拖动");
            assert_eq!(root.eq_drag_band, Some(5), "x=150 落在第 6 段（1k）");
            assert_eq!(root.settings.eq.bands[5], 3.5, "按下即跳到指针 y");
            assert_eq!(root.settings.eq.preset, "custom");
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
            assert!(root.eq_drag.unsaved(), "拖动改值后有待落盘改动");

            let y_minus_2 = crate::ui::eq::y_for_gain(-2.0, top, height);
            assert!(root.drag_sliders_move(30.0, y_minus_2), "x 换列但频段锁定");
            assert_eq!(root.eq_drag_band, Some(5), "拖动中不随 x 换段");
            assert_eq!(root.settings.eq.bands[5], -2.0);
            assert_eq!(root.settings.eq.bands[0], 2.5, "别的段不动");

            assert!(
                root.drag_sliders_move(150.0, -100.0),
                "y 出画布上沿钳到 +12"
            );
            assert_eq!(root.settings.eq.bands[5], 12.0);
            assert!(root.drag_sliders_move(150.0, 500.0), "y 出画布下沿钳到 -12");
            assert_eq!(root.settings.eq.bands[5], -12.0);

            assert!(!root.drag_sliders_move(-5.0, y_minus_2), "x 出画布忽略");
            assert_eq!(root.settings.eq.bands[5], -12.0);

            assert!(root.finish_eq_drag(), "收尾一次");
            assert!(!root.eq_drag.scrubbing());
            assert_eq!(root.eq_drag_band, None);
            assert_eq!(root.eq_drag_bounds, None);
            assert!(!root.eq_drag.unsaved());
            assert!(!root.finish_eq_drag(), "重复收尾只报一次");
        });
    }

    #[gpui::test]
    async fn eq_drag_same_value_keeps_builtin_preset(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            let top = 100.0;
            let height = 180.0;
            slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
            enable_rock_eq(root);
            let current = root.settings.eq.bands[0];
            let y = crate::ui::eq::y_for_gain(current, top, height);
            root.begin_eq_drag(15.0, y);
            assert!(root.eq_drag.scrubbing());
            assert_eq!(root.settings.eq.preset, "rock", "同值按下不切 preset");
            assert_eq!(root.settings.eq.bands[0], current);
            assert!(!root.eq_drag.unsaved(), "同值按下不算改动");
            assert!(!root.set_eq_band(0, current), "同值 set_eq_band 返回 false");
            assert_eq!(root.settings.eq.preset, "rock");

            let y_changed = crate::ui::eq::y_for_gain(current + 1.0, top, height);
            assert!(root.drag_sliders_move(15.0, y_changed));
            assert_eq!(root.settings.eq.preset, "custom", "值变了才切 custom");
            assert_eq!(root.settings.eq.bands[0], current + 1.0);
            assert!(root.eq_drag.unsaved());
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn eq_drag_uses_captured_bounds_when_scrolled(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            let top = 100.0;
            let height = 180.0;
            slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
            enable_rock_eq(root);
            let y = crate::ui::eq::y_for_gain(4.0, top, height);
            root.begin_eq_drag(150.0, y);
            assert_eq!(root.settings.eq.bands[5], 4.0);
            assert_eq!(
                root.eq_drag_bounds.map(|bounds| f32::from(bounds.origin.y)),
                Some(top),
                "按下时捕获画布位置"
            );

            // 模拟滚动：画布在窗口里挪了位置，拖动中仍按按下时捕获的位置换算。
            slider_test_bounds(&root.eq_bounds, 0.0, 400.0, 300.0, height);
            let y_after_scroll = crate::ui::eq::y_for_gain(-1.0, top, height);
            assert!(root.drag_sliders_move(150.0, y_after_scroll));
            assert_eq!(root.settings.eq.bands[5], -1.0, "按捕获的位置换算");
            assert_eq!(
                root.eq_drag_bounds.map(|bounds| f32::from(bounds.origin.y)),
                Some(top),
                "捕获的位置不变"
            );
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn finish_and_abort_eq_drag_clear_state_once(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            enable_rock_eq(root);

            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.scrubbing());
            assert!(root.eq_drag.unsaved());
            assert!(root.finish_eq_drag());
            assert!(!root.eq_drag.scrubbing());
            assert!(!root.eq_drag.unsaved());
            assert_eq!(root.eq_drag_band, None);
            assert_eq!(root.eq_drag_bounds, None);
            assert!(!root.finish_eq_drag(), "重复收尾只报一次");

            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.scrubbing());
            assert!(root.abort_eq_drag(), "打断也收尾一次");
            assert!(!root.eq_drag.scrubbing());
            assert!(!root.eq_drag.unsaved());
            assert!(!root.abort_eq_drag());
        });
    }

    #[gpui::test]
    async fn finish_and_abort_eq_drag_save_to_disk(cx: &mut TestAppContext) {
        let dir = sandbox_dir().join("eq-drag-save-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"signer_url":"http://127.0.0.1:1","cookie":""}"#).unwrap();
        let root = {
            let _theme = theme::theme_lock();
            let root = cx.new(|cx| {
                Root::build(
                    cx,
                    path.clone(),
                    sodam_core::audio::PlaybackEngine::with_no_device,
                )
            });
            theme::set_theme(ThemeKind::Dark);
            root
        };
        cx.update_entity(&root, |root, _cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            enable_rock_eq(root);

            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.unsaved());
            assert!(root.finish_eq_drag());
            block_on(root.settings_writer.flush());
            let saved = sodam_core::config::load_for_startup(&path).settings;
            assert_eq!(saved.eq.bands[5], 0.0, "松手收尾要把拖动值落盘");
            assert_eq!(saved.eq.preset, "custom");

            let y = crate::ui::eq::y_for_gain(-2.0, 100.0, 180.0);
            root.begin_eq_drag(150.0, y);
            assert!(root.eq_drag.unsaved());
            assert!(root.abort_eq_drag());
            block_on(root.settings_writer.flush());
            let saved = sodam_core::config::load_for_startup(&path).settings;
            assert_eq!(saved.eq.bands[5], -2.0, "打断收尾也要把当前值落盘");
        });
        drop(root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    async fn eq_drag_idle_flush_marks_unsaved_clean(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            enable_rock_eq(root);
            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.unsaved());
            let now = std::time::Instant::now();
            assert!(
                !root
                    .eq_drag
                    .flush_due(now + std::time::Duration::from_millis(100)),
                "才 100ms，不落盘"
            );
            assert!(
                root.eq_drag
                    .flush_due(now + std::time::Duration::from_millis(600)),
                "停手够久补一次落盘"
            );
            assert!(!root.eq_drag.unsaved(), "补落盘后不再算待落盘");
            assert!(root.eq_drag.scrubbing(), "补落盘不结束手势");
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn pressing_disabled_eq_canvas_clears_stale_eq_drag(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            root.nav = Nav::Settings;
            root.settings.eq.enabled = false;
            root.eq_drag.begin(std::time::Instant::now());
            root.eq_drag.touch(std::time::Instant::now());
            root.eq_drag_band = Some(2);
            root.eq_drag_bounds = Some(gpui::Bounds {
                origin: slider_test_point(0.0, 100.0),
                size: gpui::size(gpui::px(300.0), gpui::px(180.0)),
            });

            root.on_root_left_press(slider_test_point(150.0, 190.0), cx);

            assert!(!root.eq_drag.scrubbing(), "按关闭态画布要收掉残留 EQ 会话");
            assert_eq!(root.eq_drag_band, None);
            assert_eq!(root.eq_drag_bounds, None);
        });
    }

    #[gpui::test]
    async fn pressing_eq_keeps_eq_drag_and_clears_stale_sliders(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            default_slider_tracks(root);
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            root.nav = Nav::Settings;
            enable_rock_eq(root);
            root.volume_drag.begin(std::time::Instant::now());
            root.volume_drag.touch(std::time::Instant::now());
            root.begin_progress_drag(300.0);
            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.scrubbing());

            root.on_root_left_press(slider_test_point(150.0, 190.0), cx);

            assert!(!root.volume_drag.scrubbing(), "按 EQ 时残留音量要收");
            assert!(!root.progress_drag.scrubbing(), "按 EQ 时残留进度要收");
            assert_eq!(root.progress_preview, None, "残留进度预览要清空");
            assert!(root.eq_drag.scrubbing(), "被按到的 EQ 会话要保留");
        });
    }

    #[gpui::test]
    async fn pressing_eq_bounds_outside_settings_clears_stale_drag(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            root.nav = Nav::Home;
            enable_rock_eq(root);
            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.scrubbing());

            root.on_root_left_press(slider_test_point(150.0, 190.0), cx);

            assert!(
                !root.eq_drag.scrubbing(),
                "不在设置页时不认 eq bounds，残留会话要收掉"
            );
        });
    }

    #[gpui::test]
    async fn leaving_settings_finishes_eq_drag_and_clears_bounds(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            root.nav = Nav::Settings;
            enable_rock_eq(root);
            root.begin_eq_drag(150.0, 190.0);
            assert!(root.eq_drag.scrubbing());
            assert!(root.eq_drag.unsaved());

            root.nav = Nav::Home;
            root.on_nav_changed(cx);

            assert!(!root.eq_drag.scrubbing(), "离开设置页要收尾 EQ 拖动");
            assert!(!root.eq_drag.unsaved());
            assert_eq!(root.eq_drag_band, None);
            assert_eq!(root.eq_drag_bounds, None);
            assert!(
                root.eq_bounds.lock().unwrap().is_none(),
                "离开设置页要清 eq_bounds"
            );
        });
    }

    #[gpui::test]
    async fn external_settings_do_not_bounce_an_active_eq_drag(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let top = 100.0;
            let height = 180.0;
            slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
            enable_rock_eq(root);
            let current = root.settings.eq.bands[5];
            let y = crate::ui::eq::y_for_gain(current, top, height);
            root.begin_eq_drag(150.0, y);
            assert!(root.eq_drag.scrubbing());
            assert!(!root.eq_drag.unsaved(), "同值按下还没改动");
            let dragged = root.settings.eq.clone();
            let engine_before = root.engine.eq_control_params();

            let mut incoming = root.settings.clone();
            incoming.eq = sodam_core::eq::EqSettings {
                enabled: true,
                preset: "pop".to_string(),
                ..Default::default()
            };
            root.apply_external_settings(incoming, cx);

            assert_eq!(root.settings.eq, dragged, "拖动中外部重载不能把曲线弹回去");
            assert_eq!(root.engine.eq_control_params(), engine_before);
            assert!(root.eq_drag.unsaved(), "外部 eq 不同要标记待落盘");
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn external_settings_keep_incoming_custom_presets_during_eq_drag(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let top = 100.0;
            let height = 180.0;
            slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
            enable_rock_eq(root);
            let current = root.settings.eq.bands[5];
            let y = crate::ui::eq::y_for_gain(current, top, height);
            root.begin_eq_drag(150.0, y);
            let dragged = root.settings.eq.clone();

            let mut incoming = root.settings.clone();
            incoming.eq.custom_presets.push(custom_preset_7("外部预设"));
            incoming.eq.next_custom_id = 8;
            incoming.eq.enabled = false;
            root.apply_external_settings(incoming, cx);

            assert_eq!(root.settings.eq.bands, dragged.bands, "拖动中的曲线不变");
            assert_eq!(
                root.settings.eq.custom_presets.len(),
                1,
                "外部新增的自定义预设要保留"
            );
            assert_eq!(root.settings.eq.custom_presets[0].id, 7);
            assert_eq!(root.settings.eq.next_custom_id, 8);
            assert!(!root.settings.eq.enabled, "外部 enabled 要保留");
            assert!(root.eq_drag.unsaved(), "外部 eq 不同要标记待落盘");
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn external_settings_drop_missing_custom_preset_falls_back_to_custom(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let dragged = drag_custom_preset_7(root);
            let mut incoming = root.settings.clone();
            incoming.eq.custom_presets.clear();
            incoming.eq.next_custom_id = 8;
            root.apply_external_settings(incoming, cx);

            assert_eq!(
                root.settings.eq.preset, "custom",
                "外部删掉当前自定义预设要退回 custom"
            );
            assert_eq!(root.settings.eq.bands, dragged.bands, "拖动中的曲线不变");
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn external_settings_keep_matching_custom_preset_id(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let dragged = drag_custom_preset_7(root);
            let mut incoming = root.settings.clone();
            incoming.eq.enabled = false;
            root.apply_external_settings(incoming, cx);

            assert_eq!(
                root.settings.eq.preset, "custom:7",
                "外部预设还在且曲线一致时保留 custom:7"
            );
            assert_eq!(root.settings.eq.bands, dragged.bands, "拖动中的曲线不变");
            assert!(!root.settings.eq.enabled, "外部 enabled 要保留");
            root.finish_eq_drag();
        });
    }

    #[gpui::test]
    async fn config_poll_defers_external_apply_while_eq_drag_changes_values(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            slider_test_bounds(&root.eq_bounds, 0.0, 100.0, 300.0, 180.0);
            enable_rock_eq(root);
            let snapshot = root.settings.clone();
            root.begin_eq_drag(150.0, 190.0);
            assert_ne!(root.settings, snapshot, "拖动改值后本地设置已变");

            let mut incoming = snapshot.clone();
            incoming.eq = sodam_core::eq::EqSettings {
                enabled: true,
                preset: "pop".to_string(),
                ..Default::default()
            };
            let fingerprint = (std::time::SystemTime::now(), 1);
            root.finish_config_poll(
                sodam_core::config_watch::ReloadEvent::Apply {
                    settings: Box::new(incoming.clone()),
                    fingerprint,
                },
                snapshot,
                cx,
            );
            assert_eq!(
                root.settings.eq.preset, "custom",
                "拖动改值期间丢弃外部 Apply"
            );
            assert_ne!(root.settings.eq, incoming.eq);

            root.finish_eq_drag();
            let next_snapshot = root.settings.clone();
            root.finish_config_poll(
                sodam_core::config_watch::ReloadEvent::Apply {
                    settings: Box::new(incoming),
                    fingerprint,
                },
                next_snapshot,
                cx,
            );
            assert_eq!(root.settings.eq.preset, "pop", "下一轮外部 Apply 生效");
            assert_eq!(
                root.engine.eq_control_params(),
                (root.settings.eq.enabled, root.settings.eq.bands.0)
            );
        });
    }

    #[gpui::test]
    async fn config_poll_apply_during_clean_eq_drag_keeps_dragged_curve(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let top = 100.0;
            let height = 180.0;
            slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
            enable_rock_eq(root);
            let current = root.settings.eq.bands[5];
            let y = crate::ui::eq::y_for_gain(current, top, height);
            root.begin_eq_drag(150.0, y);
            assert!(!root.eq_drag.unsaved(), "同值按下还没改动");
            let snapshot = root.settings.clone();
            let mut incoming = snapshot.clone();
            incoming.eq = sodam_core::eq::EqSettings {
                enabled: true,
                preset: "pop".to_string(),
                ..Default::default()
            };
            let fingerprint = (std::time::SystemTime::now(), 1);
            root.finish_config_poll(
                sodam_core::config_watch::ReloadEvent::Apply {
                    settings: Box::new(incoming),
                    fingerprint,
                },
                snapshot,
                cx,
            );
            assert_eq!(
                root.settings.eq.preset, "rock",
                "拖动中外部 Apply 不弹回曲线"
            );
            assert!(root.eq_drag.unsaved(), "外部 eq 不同标记待落盘");
            root.finish_eq_drag();
        });
    }

    /// 一次性弹窗焦点标记：打开置位、取消/关闭复位；漏一处就会出现「弹窗开着但 Esc 收不到」。
    #[gpui::test]
    async fn modal_focus_pending_lifecycle(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            // 走真实的 Ask 分支打开关窗询问：应置位「待收焦点」。
            root.settings.close_action = "ask".to_string();
            assert!(!root.handle_close_request(cx), "每次询问要拦下关窗");
            assert!(root.close_prompt.is_some(), "要弹出询问");
            assert!(root.modal_focus_pending, "打开弹窗要置位待收焦点");
            root.search_focus_pending = true;
            root.cancel_close_prompt(cx);
            assert!(!root.modal_focus_pending, "取消关窗询问后要复位");
            assert!(
                !root.search_focus_pending,
                "取消关窗询问后要丢掉待聚焦搜索框"
            );

            // 重开登录：弹窗刚打开，要重新置位。
            root.restart_login(cx);
            assert!(root.modal_focus_pending, "重开登录后要置位");

            // 关闭登录弹窗：一次断三样——弹窗收起、标记复位、代际 +1（在飞的轮询下一拍自退）。
            // close_login_modal 只在弹窗开着时才生效，所以先把开关打开。
            root.login_modal_open = true;
            root.search_focus_pending = true;
            let epoch_before = root.login_epoch;
            root.close_login_modal(cx);
            assert!(!root.login_modal_open, "关闭后登录弹窗要收起");
            assert!(!root.modal_focus_pending, "关闭登录弹窗后要复位");
            assert!(
                !root.search_focus_pending,
                "关闭登录弹窗后要丢掉待聚焦搜索框"
            );
            assert_eq!(
                root.login_epoch,
                epoch_before.wrapping_add(1),
                "关闭登录弹窗要换代，作废在飞的轮询"
            );
        });
    }

    fn track(id: &str) -> TrackItem {
        TrackItem {
            id: id.to_string(),
            title: format!("曲目{id}"),
            ..Default::default()
        }
    }

    fn playlist(id: &str, title: &str) -> PlaylistItem {
        PlaylistItem {
            id: id.to_string(),
            title: title.to_string(),
            ..Default::default()
        }
    }

    /// 给滑条轨道塞一个测量好的矩形（模拟画布测到的位置）。
    fn slider_test_bounds(
        slot: &std::sync::Arc<std::sync::Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) {
        use gpui::{px, size, Bounds, Point};
        *slot.lock().unwrap() = Some(Bounds {
            origin: Point { x: px(x), y: px(y) },
            size: size(px(w), px(h)),
        });
    }

    fn slider_test_point(x: f32, y: f32) -> gpui::Point<gpui::Pixels> {
        use gpui::px;
        gpui::Point { x: px(x), y: px(y) }
    }

    fn enable_rock_eq(root: &mut Root) {
        root.settings.eq = rock_eq();
        root.settings.eq.enabled = true;
        root.engine.set_eq(&root.settings.eq);
    }

    fn custom_preset_7(name: &str) -> sodam_core::eq::CustomPreset {
        sodam_core::eq::CustomPreset {
            id: 7,
            name: Some(name.to_string()),
            bands: sodam_core::eq::BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        }
    }

    fn drag_custom_preset_7(root: &mut Root) -> sodam_core::eq::EqSettings {
        let top = 100.0;
        let height = 180.0;
        slider_test_bounds(&root.eq_bounds, 0.0, top, 300.0, height);
        root.settings
            .eq
            .custom_presets
            .push(custom_preset_7("当前预设"));
        root.settings.eq.next_custom_id = 8;
        assert!(root.settings.eq.select_custom(7));
        root.settings.eq.enabled = true;
        root.engine.set_eq(&root.settings.eq);
        let current = root.settings.eq.bands[5];
        let y = crate::ui::eq::y_for_gain(current, top, height);
        root.begin_eq_drag(150.0, y);
        root.settings.eq.clone()
    }

    /// 两条滑条都按默认尺寸量好（音量宽度/命中带取 widget 常量、进度 300×14），省得每条用例各抄两行。
    ///
    /// 注意：命中带高度是布局常量（widget 里 `.h(px(hit))`），这里只按同一常量造 bounds，
    /// 并没有用例守着它真实渲染出来是多少；命中带手感靠真机验收，别以为这里覆盖到了。
    fn default_slider_tracks(root: &Root) {
        slider_test_bounds(
            &root.volume_track_bounds,
            0.0,
            0.0,
            crate::ui::player_bar::VOLUME_TRACK_W,
            crate::ui::player_bar::VOLUME_HIT_H,
        );
        slider_test_bounds(&root.progress_track_bounds, 200.0, 0.0, 300.0, 14.0);
    }

    /// 按在进度条上：进度条自己开的会话保留、预览照常；残留的旧音量会话被收掉。
    #[gpui::test]
    async fn pressing_progress_clears_a_stale_volume_drag(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            default_slider_tracks(root);
            // 上次音量 / EQ 拖动丢了松手：会话还挂着、还有未落盘的改动。
            root.volume_drag.begin(std::time::Instant::now());
            root.volume_drag.touch(std::time::Instant::now());
            root.eq_drag.begin(std::time::Instant::now());
            root.eq_drag.touch(std::time::Instant::now());
            // 这次按在进度条上，进度条自己开新会话。
            root.begin_progress_drag(300.0);
            assert!(root.progress_drag.scrubbing(), "进度条自己开了会话");

            root.on_root_left_press(slider_test_point(300.0, 5.0), cx);

            assert!(!root.volume_drag.scrubbing(), "残留音量会话要被收掉");
            assert!(!root.eq_drag.scrubbing(), "残留 EQ 会话要被收掉");
            assert!(root.progress_drag.scrubbing(), "进度会话要保留");
            assert!(root.progress_preview.is_some(), "进度预览照常");
        });
    }

    /// 按在别处：两条残留会话都收掉，进度预览清空（不 seek）。
    #[gpui::test]
    async fn pressing_elsewhere_clears_both_stale_drags(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            default_slider_tracks(root);
            root.begin_progress_drag(250.0);
            assert!(root.progress_preview.is_some(), "进度预览已开");
            root.volume_drag.begin(std::time::Instant::now());
            root.volume_drag.touch(std::time::Instant::now());
            root.eq_drag.begin(std::time::Instant::now());
            root.eq_drag.touch(std::time::Instant::now());
            root.eq_drag_band = Some(2);
            root.eq_drag_bounds = Some(gpui::Bounds {
                origin: slider_test_point(0.0, 100.0),
                size: gpui::size(gpui::px(300.0), gpui::px(180.0)),
            });

            root.on_root_left_press(slider_test_point(150.0, 200.0), cx);

            assert!(!root.progress_drag.scrubbing(), "点别处：进度残留要收");
            assert_eq!(root.progress_preview, None, "点别处：预览要清空");
            assert!(!root.volume_drag.scrubbing(), "点别处：音量残留要收");
            assert!(!root.eq_drag.scrubbing(), "点别处：EQ 残留要收");
            assert_eq!(root.eq_drag_band, None, "点别处：锁定的频段要清");
            assert_eq!(root.eq_drag_bounds, None, "点别处：捕获的画布位置要清");
        });
    }

    /// 按在音量条上：残留的旧进度会话要被收掉、预览清空，音量侧保留。
    #[gpui::test]
    async fn pressing_volume_clears_a_stale_progress_drag(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            default_slider_tracks(root);
            root.begin_progress_drag(300.0);
            assert!(root.progress_preview.is_some(), "进度预览已开");
            root.eq_drag.begin(std::time::Instant::now());
            root.eq_drag.touch(std::time::Instant::now());
            // 这次按在音量条上，音量条自己开新会话。
            root.begin_volume_drag(50.0);
            assert!(root.volume_drag.scrubbing(), "音量条自己开了会话");

            root.on_root_left_press(slider_test_point(50.0, 8.0), cx);

            assert!(
                !root.progress_drag.scrubbing(),
                "按音量条时残留进度会话要收"
            );
            assert_eq!(root.progress_preview, None, "残留进度预览要清空");
            assert!(!root.eq_drag.scrubbing(), "按音量条时残留 EQ 会话要收");
            assert!(root.volume_drag.scrubbing(), "被按到的音量会话要保留");
        });
    }

    /// 音量条映射：#377 修完之后，按在滑块中心音量不跳，按在轨道某点音量等于该点比例。
    #[gpui::test]
    async fn pressing_volume_maps_x_to_the_thumb_center(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            default_slider_tracks(root);
            // 直接用 widget 画滑块的那套几何算中心，别在用例里另抄一份公式。
            let thumb = crate::ui::player_bar::VOLUME_THUMB;
            let center = |v: f32| crate::ui::player_bar::volume_thumb_left(v) + thumb / 2.0;
            // 特意用 0.25 这种偏轴音量：旧公式（忘了扣半个滑块）会把 center(0.25) 算偏到
            // 约 0.279 而跳一下；新公式按在滑块中心应原样回到 0.25。
            root.settings.set_volume(0.25);
            root.begin_volume_drag(center(0.25));
            assert!(
                (root.settings.volume - 0.25).abs() < 1e-6,
                "按在滑块中心，音量不该变"
            );
            // 按到 60% 的滑块中心，音量应变成 0.6。
            root.begin_volume_drag(center(0.6));
            assert!(
                (root.settings.volume - 0.6).abs() < 1e-6,
                "按在轨道某点，音量等于该点比例"
            );
        });
    }

    /// 音量快捷键：加一档夹在 1、减一档夹在 0，不环绕；静音前音量记忆不乱。
    ///
    /// 步长用 `shortcuts::VOLUME_STEP` 而不是字面量：改常量时这条用例跟着变。
    #[gpui::test]
    async fn adjust_volume_clamps_and_keeps_pre_mute(cx: &mut TestAppContext) {
        let step = crate::shortcuts::VOLUME_STEP;
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            // 先把引擎和配置都落在 0.5。开头引擎快照跟配置默认值本来就都是 1.0，
            // 直接加一档两边恰好又相等，断言会变成空转；先制造差距才测得出有没有真调引擎。
            root.set_volume(0.5);
            assert!(engine_volume_follows_settings(root), "基线音量要同步到引擎");
            root.set_volume(1.0 - step / 2.0);
            root.adjust_volume(step, cx);
            assert!(
                (root.settings.volume - 1.0).abs() < 1e-6,
                "再加一档应停在 1，不环绕"
            );
            // 键盘路径也得把音量喂给引擎：只改配置不调引擎的话，界面变了但声音没变。
            assert!(
                engine_volume_follows_settings(root),
                "音量快捷键要把新值送到引擎"
            );
            root.adjust_volume(-step, cx);
            assert!(
                (root.settings.volume - (1.0 - step)).abs() < 1e-6,
                "从 1 减一档是 1 减步长"
            );
            assert!(
                engine_volume_follows_settings(root),
                "减音量同样要同步到引擎"
            );
            // 按到底：volume_before_mute 保留最后一个非零档，点喇叭回到它。
            // 这条靠 `Settings::set_volume` 里的 `volume > 0.0` 判断保着，adjust_volume 不另写。
            root.set_volume(step / 2.0);
            root.adjust_volume(-step, cx);
            assert!((root.settings.volume - 0.0).abs() < 1e-6, "再减一档夹在 0");
            assert!(
                (root.settings.volume_before_mute - step / 2.0).abs() < 1e-6,
                "按到 0 不更新静音前音量"
            );
            root.adjust_volume(step, cx);
            assert!(
                (root.settings.volume - step).abs() < 1e-6,
                "从 0 加一档回到步长"
            );
        });
    }

    /// 失焦收尾只在「失焦」那一拍发生：仍激活不收，失焦收一次（音量落盘、进度丢预览不 seek）。
    #[gpui::test]
    async fn deactivate_aborts_an_active_drag_once(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            default_slider_tracks(root);
            root.volume_drag.begin(std::time::Instant::now());
            root.volume_drag.touch(std::time::Instant::now());
            root.begin_progress_drag(300.0);
            assert!(root.progress_preview.is_some(), "先造一个进度预览");
            root.eq_drag.begin(std::time::Instant::now());
            root.eq_drag.touch(std::time::Instant::now());
            root.eq_drag_band = Some(5);
            root.eq_drag_bounds = Some(gpui::Bounds {
                origin: slider_test_point(0.0, 100.0),
                size: gpui::size(gpui::px(300.0), gpui::px(180.0)),
            });
            assert!(!root.finish_drags_on_deactivate(true), "仍激活：不收尾");
            assert!(root.volume_drag.scrubbing(), "仍激活：音量会话还在");
            assert!(root.eq_drag.scrubbing(), "仍激活：EQ 会话还在");
            assert!(root.finish_drags_on_deactivate(false), "失焦：收尾一次");
            assert!(!root.volume_drag.scrubbing(), "失焦：音量会话收掉");
            assert!(!root.progress_drag.scrubbing(), "失焦：进度会话收掉");
            assert!(!root.eq_drag.scrubbing(), "失焦：EQ 会话收掉");
            assert_eq!(root.eq_drag_band, None, "失焦：锁定的频段要清");
            assert_eq!(root.eq_drag_bounds, None, "失焦：捕获的画布位置要清");
            assert_eq!(root.progress_preview, None, "失焦：进度预览丢弃");
            assert!(
                !root.finish_drags_on_deactivate(false),
                "再失焦：没有会话可收"
            );
        });
    }

    /// 隐藏到托盘前把滑条会话收掉：handle_close_request 放行，音量会话不再挂着。
    #[gpui::test]
    async fn hiding_to_tray_aborts_slider_drags(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            use sodam_core::config::CloseAction;
            root.settings.close_action = CloseAction::Hide.key().to_string();
            root.tray_available.store(true, Ordering::Release);
            // 只造一个「按住但没改值」的会话：不需要落盘，免得把 close_action 写进共享沙箱配置。
            root.volume_drag.begin(std::time::Instant::now());
            assert!(root.volume_drag.scrubbing(), "先造一个音量会话");
            root.eq_drag.begin(std::time::Instant::now());
            assert!(root.eq_drag.scrubbing(), "先造一个 EQ 会话");

            let should_close = root.handle_close_request(cx);
            assert!(should_close, "收进托盘：放行关窗");
            assert!(!root.volume_drag.scrubbing(), "隐藏前音量会话要收掉");
            assert!(!root.eq_drag.scrubbing(), "隐藏前 EQ 会话要收掉");
        });
    }

    /// 被顶掉的电台装载回来：用户已选的队列一个字节都不许动。
    ///
    /// 旧装载发起后，更晚的装载接手（换队代数被推走）；旧结果再回来，
    /// 认领不到就整份丢——队列、来源、切换态（归新装载）、页面都不动。
    #[gpui::test]
    async fn a_superseded_radio_load_leaves_the_selected_queue_alone(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue_origin = QueueOrigin::Playlist("user-pick".to_string());
            root.queue.replace(vec![track("user-1")], 0);
            let stale_seq =
                root.begin_queue_switch(QueueOrigin::Radio("radio-a".to_string()), "电台A", cx);
            root.begin_queue_switch(QueueOrigin::Playlist("late".to_string()), "歌单B", cx);

            let nav_before = root.nav_seq;
            let queue_before: Vec<String> = root
                .queue
                .tracks()
                .iter()
                .map(|track| track.id.clone())
                .collect();
            let origin_before = root.queue_origin.clone();
            let switching_before = root.switching_queue.clone();

            root.scene_radio_load_settled(
                stale_seq,
                nav_before,
                playlist("radio-a", "电台A"),
                Ok(vec![track("r-1"), track("r-2")]),
                cx,
            );

            assert_eq!(
                root.queue
                    .tracks()
                    .iter()
                    .map(|t| t.id.clone())
                    .collect::<Vec<_>>(),
                queue_before,
                "旧结果不许换掉用户的队列"
            );
            assert_eq!(root.queue_origin, origin_before, "来源不许被旧结果改写");
            assert_eq!(
                root.switching_queue, switching_before,
                "切换态归更晚那次装载，旧回调不许收走"
            );
            assert_eq!(root.nav_seq, nav_before, "旧回调不许挪页面");
        });
    }

    /// 现行代数的电台装载落地：队列换成电台内容，切换态收干净。
    #[gpui::test]
    async fn a_current_radio_load_replaces_the_queue(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("user-1")], 0);
            let switch_seq =
                root.begin_queue_switch(QueueOrigin::Radio("radio-a".to_string()), "电台A", cx);
            let load_nav_seq = root.nav_seq;

            root.scene_radio_load_settled(
                switch_seq,
                load_nav_seq,
                playlist("radio-a", "电台A"),
                Ok(vec![track("r-1"), track("r-2")]),
                cx,
            );

            assert_eq!(root.queue.len(), 2, "认领到的装载必须真的换队列");
            assert_eq!(root.queue.tracks()[0].id, "r-1");
            assert_eq!(
                root.queue_origin,
                QueueOrigin::Radio("radio-a".to_string()),
                "来源改成这次装载的电台"
            );
            assert_eq!(root.switching_queue, None, "自己留下的切换态由自己收");
        });
    }

    /// 用户点了别的歌（作废换队）之后，迟到的歌单装载回来不许顶掉他正在听的队列。
    #[gpui::test]
    async fn a_superseded_playlist_load_leaves_the_user_queue_alone(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue_origin = QueueOrigin::Playlist("user-pick".to_string());
            root.queue.replace(vec![track("user-1")], 0);
            let stale_seq = root.begin_queue_switch(
                QueueOrigin::Playlist("late-playlist".to_string()),
                "歌单A",
                cx,
            );
            // 用户显式换队：作废在飞装载，切换态也由这一下收走。
            root.abandon_queue_switch();

            let queue_before: Vec<String> = root
                .queue
                .tracks()
                .iter()
                .map(|track| track.id.clone())
                .collect();
            let origin_before = root.queue_origin.clone();

            root.scene_playlist_load_settled(
                stale_seq,
                root.nav_seq,
                Nav::Scenes,
                playlist("late-playlist", "歌单A"),
                Ok(vec![track("p-1"), track("p-2")]),
                cx,
            );

            assert_eq!(
                root.queue
                    .tracks()
                    .iter()
                    .map(|t| t.id.clone())
                    .collect::<Vec<_>>(),
                queue_before,
                "用户选的队列不许被顶掉"
            );
            assert_eq!(root.queue_origin, origin_before, "来源还是他自己那份");
            assert_eq!(root.switching_queue, None, "加载态由作废方收，回调不许碰");
        });
    }

    /// 现行代数的歌单装载落地：队列换成歌单内容，切换态收干净。
    #[gpui::test]
    async fn a_current_playlist_load_replaces_the_queue(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("user-1")], 0);
            let switch_seq = root.begin_queue_switch(
                QueueOrigin::Playlist("late-playlist".to_string()),
                "歌单A",
                cx,
            );
            let load_nav_seq = root.nav_seq;

            root.scene_playlist_load_settled(
                switch_seq,
                load_nav_seq,
                Nav::Scenes,
                playlist("late-playlist", "歌单A"),
                Ok(vec![track("p-1"), track("p-2")]),
                cx,
            );

            assert_eq!(root.queue.len(), 2, "认领到的装载必须真的换队列");
            assert_eq!(
                root.queue_origin,
                QueueOrigin::Playlist("late-playlist".to_string())
            );
            assert_eq!(root.switching_queue, None, "自己留下的切换态由自己收");
        });
    }

    /// 请求序号被推走后，迟到的推荐成功结果什么都不许写：loading 与切换态
    /// 归更晚那次装载，队列也不动。
    #[gpui::test]
    async fn a_superseded_recommendation_lands_nothing(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.loading_recommendation = true;
            let switch_seq = root.begin_queue_switch(QueueOrigin::Feed, "推荐队列", cx);
            let load_nav_seq = root.nav_seq;
            let load_seq = root.recommendation_load_seq;
            // 生产里由 start_recommendation / 换源动作推：更晚的装载接手。
            root.recommendation_load_seq = root.recommendation_load_seq.wrapping_add(1);

            let switching_before = root.switching_queue.clone();
            let queue_before = root.queue.len();

            root.recommendation_load_settled(
                RecommendationLoadTicket {
                    load_seq,
                    load_nav_seq,
                    switch_seq,
                },
                false,
                true,
                Some(Ok(sodam_core::library::RecommendedStart {
                    source: RecommendationSource::new(),
                    tracks: vec![track("r-1")],
                })),
                cx,
            );

            assert_eq!(root.queue.len(), queue_before, "过期结果不许换队列");
            assert!(
                root.loading_recommendation,
                "加载态由更晚那次装载保管，过期回调不许碰"
            );
            assert_eq!(
                root.switching_queue, switching_before,
                "切换态归更晚那次装载"
            );
            assert_eq!(root.recommendation_error, None);
        });
    }

    /// 序号过期的推荐回调连**失败**也要丢：错误写进 `recommendation_error`
    /// 会把推荐页顶进终态，替别人报错（#331 的审查结论）。
    #[gpui::test]
    async fn a_superseded_recommendation_discards_errors(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.loading_recommendation = true;
            let switch_seq = root.begin_queue_switch(QueueOrigin::Feed, "推荐队列", cx);
            let load_nav_seq = root.nav_seq;
            let load_seq = root.recommendation_load_seq;
            root.recommendation_load_seq = root.recommendation_load_seq.wrapping_add(1);

            let nav_before = root.nav_seq;

            root.recommendation_load_settled(
                RecommendationLoadTicket {
                    load_seq,
                    load_nav_seq,
                    switch_seq,
                },
                false,
                true,
                Some(Err(anyhow::anyhow!("网络断开"))),
                cx,
            );

            assert_eq!(root.recommendation_error, None, "过期失败不许写错误终态");
            assert_eq!(root.nav_seq, nav_before, "过期失败不许挪页面");
        });
    }

    /// 现行代数的推荐装载落地：队列换成推荐内容，切换态与加载态都收干净。
    #[gpui::test]
    async fn a_current_recommendation_replaces_the_queue(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("user-1")], 0);
            root.loading_recommendation = true;
            let load_seq = root.recommendation_load_seq;
            let switch_seq = root.begin_queue_switch(QueueOrigin::Feed, "推荐队列", cx);
            let load_nav_seq = root.nav_seq;

            root.recommendation_load_settled(
                RecommendationLoadTicket {
                    load_seq,
                    load_nav_seq,
                    switch_seq,
                },
                false,
                false,
                Some(Ok(sodam_core::library::RecommendedStart {
                    source: RecommendationSource::new(),
                    tracks: vec![track("r-1"), track("r-2")],
                })),
                cx,
            );

            assert_eq!(root.queue.len(), 2, "认领到的装载必须真的换队列");
            assert_eq!(root.queue_origin, QueueOrigin::Feed);
            assert_eq!(root.nav, Nav::Home);
            assert_eq!(root.switching_queue, None, "自己留下的切换态由自己收");
            assert!(!root.loading_recommendation, "加载态由自己收");
            assert!(root.recommendation.is_some(), "分页源要跟着就位");
        });
    }

    /// 换队票过期但请求代数还在位：认领失败的分支不许落账。
    ///
    /// 现在生产里所有推走换队票的动作都会顺手推请求代数，这道分支是纵深
    /// 防御；守住它，将来谁改了序号推进的时序，这里立刻见红。落账顺序是
    /// 先收**自己请求**的加载态（代数还在位，loading 归它），再到认领那步
    /// 被推走——所以 `Some(Err)` / 超时的 `None` 都不许碰队列、页面和
    /// 更晚那次装载的切换态，错误也不许写进终态。
    #[gpui::test]
    async fn a_stale_switch_ticket_discards_the_result_even_with_a_current_load_seq(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("user-1")], 0);
            root.loading_recommendation = true;
            let load_seq = root.recommendation_load_seq;
            let stale_seq = root.begin_queue_switch(QueueOrigin::Feed, "旧推荐", cx);
            let load_nav_seq = root.nav_seq;
            // 只推换队代数、不推请求代数：把认领失败的那条分支单独拎出来。
            root.begin_queue_switch(QueueOrigin::Playlist("late".to_string()), "歌单B", cx);

            let switching_before = root.switching_queue.clone();
            let queue_before: Vec<String> = root
                .queue
                .tracks()
                .iter()
                .map(|track| track.id.clone())
                .collect();
            let nav_before = root.nav_seq;

            // 失败结果：认领不到，错误不许落账。
            root.recommendation_load_settled(
                RecommendationLoadTicket {
                    load_seq,
                    load_nav_seq,
                    switch_seq: stale_seq,
                },
                false,
                true,
                Some(Err(anyhow::anyhow!("网络断开"))),
                cx,
            );

            assert_eq!(root.recommendation_error, None, "过期失败不许写错误终态");
            // 落账顺序：请求代数还在位时，这次回调先收掉**自己请求**的加载态，
            // 然后在认领那一步被推走——loading 归它，switching 归更晚那次装载。
            assert!(
                !root.loading_recommendation,
                "请求代数还在位，加载态由这次回调自己收"
            );
            assert_eq!(root.switching_queue, switching_before, "切换态还是歌单B的");

            // 超时的 `None` 结果：同样整份丢。
            root.recommendation_load_settled(
                RecommendationLoadTicket {
                    load_seq,
                    load_nav_seq,
                    switch_seq: stale_seq,
                },
                false,
                true,
                None,
                cx,
            );

            assert_eq!(
                root.queue
                    .tracks()
                    .iter()
                    .map(|t| t.id.clone())
                    .collect::<Vec<_>>(),
                queue_before,
                "过期结果不许换掉用户的队列"
            );
            assert_eq!(
                root.switching_queue, switching_before,
                "切换态归更晚那次装载"
            );
            assert_eq!(root.nav_seq, nav_before, "过期回调不许挪页面");
        });
    }

    /// 激活推荐队列前同样要认领：票被推走时队列一个字节都不许动。
    ///
    /// `start_recommendation` 与 `start_scene_queue` 的成功结果都从这条路落地。
    #[gpui::test]
    async fn a_superseded_ticket_never_lands_in_activate_recommended_queue(
        cx: &mut TestAppContext,
    ) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("user-1")], 0);
            let stale_seq = root.begin_queue_switch(QueueOrigin::Feed, "旧", cx);
            root.begin_queue_switch(QueueOrigin::Playlist("late".to_string()), "歌单B", cx);

            let queue_before: Vec<String> = root
                .queue
                .tracks()
                .iter()
                .map(|track| track.id.clone())
                .collect();

            root.activate_recommended_queue(
                RecommendationSource::new(),
                vec![track("r-1")],
                "推荐",
                false,
                LoadTicket {
                    take_over: ViewTakeover::Take,
                    switch_seq: stale_seq,
                },
                cx,
            );

            assert_eq!(
                root.queue
                    .tracks()
                    .iter()
                    .map(|t| t.id.clone())
                    .collect::<Vec<_>>(),
                queue_before,
                "旧票不许换队列"
            );
            assert_eq!(
                root.switching_queue,
                Some(QueueOrigin::Playlist("late".to_string())),
                "切换态还是新装载的"
            );
        });
    }

    /// 页面被人换走（`ViewTakeover::Keep`）时结果整份丢掉：认领照样成功
    /// （切换态收走），但队列不许换——这份结果不属于他此刻在看的页面。
    #[gpui::test]
    async fn activate_recommended_queue_honors_a_kept_view(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue.replace(vec![track("user-1")], 0);
            let switch_seq = root.begin_queue_switch(QueueOrigin::Feed, "推荐队列", cx);

            let queue_before = root.queue.len();

            root.activate_recommended_queue(
                RecommendationSource::new(),
                vec![track("r-1")],
                "推荐",
                false,
                LoadTicket {
                    take_over: ViewTakeover::Keep,
                    switch_seq,
                },
                cx,
            );

            assert_eq!(root.switching_queue, None, "认领成功，切换态照常收走");
            assert_eq!(root.queue.len(), queue_before, "Keep 的结果不许换队列");
            assert_eq!(root.queue.tracks()[0].id, "user-1");
        });
    }

    /// 电台装载失败回来，人已经翻去了别的页面：只汇报一次，不许拽回听歌模式页。
    ///
    /// 失败分支同样先认领：票还在才谈得上落地；`nav_seq` 变了说明他自己走开，
    /// 这一个迟到的失败不该把页面顶掉。
    #[gpui::test]
    async fn a_failed_radio_load_does_not_drag_the_user_back(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue_origin = QueueOrigin::Playlist("user-pick".to_string());
            root.queue.replace(vec![track("user-1")], 0);
            let switch_seq =
                root.begin_queue_switch(QueueOrigin::Radio("radio-a".to_string()), "电台A", cx);
            let load_nav_seq = root.nav_seq;
            // 用户翻去了别处：比装载记下的快照新（Cookie 为空，换页不带自动装载）。
            root.set_nav(Nav::Home, cx);
            let nav_after_user = root.nav_seq;

            root.scene_radio_load_settled(
                switch_seq,
                load_nav_seq,
                playlist("radio-a", "电台A"),
                Err(anyhow::anyhow!("网络断开")),
                cx,
            );

            assert_eq!(root.nav, Nav::Home, "用户自己走开的页面不许被失败顶掉");
            assert_eq!(root.nav_seq, nav_after_user, "失败不许挪页面");
            assert_eq!(
                root.queue_origin,
                QueueOrigin::Playlist("user-pick".to_string())
            );
            assert_eq!(root.queue.len(), 1, "失败的电台不许换队列");
            assert_eq!(root.switching_queue, None, "认领成功，切换态照常收走");
            assert_eq!(root.messages.len(), 1, "失败要汇报一次，但只许汇报一次");
        });
    }

    /// 空歌单落地：队列不换、状态行给提示，把人带回有重试入口的听歌模式页。
    ///
    /// 人还停在这次装载带出来的歌词页上：停在一首不响的旧歌上没有出口，
    /// 回到 `Nav::Scenes` 才有重试。
    #[gpui::test]
    async fn an_empty_playlist_load_leaves_the_queue_alone(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            root.queue_origin = QueueOrigin::Playlist("user-pick".to_string());
            root.queue.replace(vec![track("user-1")], 0);
            let switch_seq = root.begin_queue_switch(
                QueueOrigin::Playlist("late-playlist".to_string()),
                "歌单A",
                cx,
            );
            let load_nav_seq = root.nav_seq;

            root.scene_playlist_load_settled(
                switch_seq,
                load_nav_seq,
                Nav::Scenes,
                playlist("late-playlist", "歌单A"),
                Ok(vec![]),
                cx,
            );

            assert_eq!(
                root.queue_origin,
                QueueOrigin::Playlist("user-pick".to_string())
            );
            assert_eq!(root.queue.len(), 1, "空结果不许换掉队列");
            assert_eq!(root.switching_queue, None, "认领成功，切换态照常收走");
            assert_eq!(root.nav, Nav::Scenes, "回有重试入口的页面");
        });
    }

    /// 已在专辑页时，再点当前专辑曲目的封面或播放条标题，不该清空列表重载。
    #[gpui::test]
    async fn reopening_the_current_album_is_a_noop(cx: &mut TestAppContext) {
        use sodam_core::models::{AlbumDetail, AlbumItem};

        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let album = AlbumItem {
                id: "album-1".to_string(),
                title: "专辑一".to_string(),
                ..Default::default()
            };
            let song = TrackItem {
                album_id: album.id.clone(),
                ..track("song-1")
            };
            root.nav = Nav::Album;
            root.open_album = Some(AlbumDetail {
                album,
                tracks: vec![song.clone()],
            });
            root.loading_album = false;
            let before = root.open_album.clone();

            root.open_track_album(song, cx);

            assert_eq!(root.open_album, before, "当前专辑不该被清空重载");
            assert!(!root.loading_album, "不该进入重载态");
            assert_eq!(root.nav, Nav::Album);
        });
    }

    /// 已在音乐人页时，再点当前音乐人曲目的歌手名或播放条歌手名，不该重载详情。
    #[gpui::test]
    async fn reopening_the_current_artist_is_a_noop(cx: &mut TestAppContext) {
        use sodam_core::models::{ArtistDetail, ArtistItem};

        let root = open_root(cx);
        cx.update_entity(&root, |root, cx| {
            let artist = ArtistItem {
                id: "artist-1".to_string(),
                name: "歌手一".to_string(),
                ..Default::default()
            };
            let song = TrackItem {
                artist_id: artist.id.clone(),
                ..track("song-1")
            };
            root.nav = Nav::Artist;
            root.open_artist = Some(ArtistDetail {
                artist,
                tracks: vec![song.clone()],
                ..Default::default()
            });
            root.loading_artist = false;
            let before = root.open_artist.clone();

            root.open_track_artist(song, cx);

            assert_eq!(root.open_artist, before, "当前音乐人详情不该被清空重载");
            assert!(!root.loading_artist, "不该进入重载态");
            assert_eq!(root.nav, Nav::Artist);
        });
    }

    /// fixture 防线自检：断言的是 `Root::new` **构造时的真实状态**。
    ///
    /// 沙箱 config.json 在构造之前写好，所以这里的字段就是构造的输入。
    /// 不断言 `nav`：debug 构建下 `Root::new` 会读临时目录里的歌词样张文件
    /// （app.rs 的 `/tmp/sodam-lyrics-demo` 入口），残留文件会把初始页改成
    /// Lyrics——那是与登录无关的正交因素，防线本身由下面两项守护。
    #[gpui::test]
    async fn fixture_defenses_are_in_place(cx: &mut TestAppContext) {
        let root = open_root(cx);
        cx.update_entity(&root, |root, _cx| {
            assert!(
                root.settings.cookie.is_empty(),
                "构造输入必须未登录：登录态会在构造期发账户 / 收藏 / 推荐请求"
            );
            assert_eq!(
                root.settings.signer_url, "http://127.0.0.1:1",
                "签名器必须不可达：teardown flush 的在飞请求靠它挡在签名一步"
            );
        });
        // 环境指进沙箱：Root::new 读到的配置文件路径与缓存根都在临时目录里。
        let config_path = std::env::var("SODAM_CONFIG_PATH").expect("沙箱已由 ctor 指定");
        assert!(
            std::path::Path::new(&config_path).starts_with(std::env::temp_dir()),
            "配置路径必须落在临时目录，不许指向用户真实配置"
        );
    }
}
