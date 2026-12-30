//! 播放进度 / 时长上报。
//!
//! 官方客户端把「进度 / 时长」交给 applog 埋点（`mcs.zijieapi.com`），把「播放计数」
//! 交给业务接口 `ReportAction`。报文与请求都在 `libresoda::soda::report` 里，本模块只
//! 负责**跟踪播放状态**（开播 / 首次进度 / 暂停 / 播完 / 切歌），再调用 libresoda。
//!
//! 所有网络调用都在后台线程里做，绝不阻塞 UI / 音频线程。

use std::time::{Duration, Instant};

use libresoda::soda::media_ref::MediaRef;
use libresoda::{ApplogIdentity, MediaPlayed, PlayAction, PlayEndReason, Soda};

use crate::audio::PlaybackSnapshot;
use crate::config::Settings;
use crate::log_outlet::{log_event, LogLevel, LogTopic};
use crate::session::Session;

/// 单次观察的最大计时间隔（毫秒）。系统睡眠 / 卡顿后的巨大会话被截断，
/// 避免把「实际没播」的时间算进时长。心跳空闲档正好 1s，档位不能再拉长，
/// 否则多出的收听时长会被静默截掉。
const MAX_TICK_MS: i64 = 1_000;

/// 首次进度上报阈值（秒）：进度越过它才认为「真的开始放了」。
const PROGRESS_THRESHOLD_SECONDS: f64 = 0.5;

/// 换身份闸门的兜底时限：引擎迟迟不推进 `forget_seq`（锁坏了 / 线程卡死）时
/// 强制放行。宁可多认一拍，也不能让换号之后的播放上报一直静默丢失。
const IDENTITY_GATE_TIMEOUT: Duration = Duration::from_secs(5);

/// 当前这一首的跟踪状态。
#[derive(Debug, Clone)]
struct CurrentPlay {
    track_id: String,
    media_type: String,
    duration_seconds: f64,
    /// 实际播放毫秒（暂停不计）。
    played_ms: i64,
    /// 首次进度是否已上报（官方 `progressedReported`）。
    progress_reported: bool,
    /// 是否观察到播放完成（引擎 `finished`）。
    finished: bool,
}

/// 一条已结束的播放记录（官方 `PlayRecord`），用于拼 `played_media`。
#[derive(Debug, Clone)]
struct PlayedRecord {
    media_id: String,
    media_type: String,
    duration_seconds: i64,
    played_ms: i64,
}

/// 保留的播放记录条数（官方 `finishPlayRecord` 也是 100）。
const MAX_RECORDS: usize = 100;
/// `played_media` 一次最多回传的条数（官方 `getMediaPlayed` 的 `MAX_COUNT`）。
const MAX_PLAYED_MEDIA: usize = 30;

/// 换身份后的观察闸门：等引擎的 `forget_seq` 走到 `until_forget_seq`
/// 才恢复收曲；`deadline` 是引擎迟迟不确认时的兜底放行时刻。
#[derive(Clone, Copy)]
struct IdentityGate {
    until_forget_seq: u64,
    deadline: Instant,
}

/// 播放上报器：由 UI 心跳周期性喂 [`PlaybackSnapshot`]。
pub struct PlayReporter {
    settings: Settings,
    identity: ApplogIdentity,
    current: Option<CurrentPlay>,
    /// 已结束的播放记录（最近在后），用于 `played_media`。
    records: Vec<PlayedRecord>,
    last_observe: Instant,
    /// 上一拍是否在播（识别「播放 → 暂停」）。
    was_playing: bool,
    /// 上一拍是否真的在出声（在播且不在重连窗口）：切歌结算只看这个。
    was_audible: bool,
    /// 换身份后的观察闸门：到点前喂来的曲目都可能是排队旧装载写回的残留。
    gate: Option<IdentityGate>,
    /// 热换号保留声音时，旧账号已经提交给引擎的装载不能计入新账号。
    ignore_through_load: Option<u64>,
    /// 是否真的发网络请求（单测里关掉，避免真发埋点）。
    emit: bool,
    /// 单测用：每次上报结束记一笔（是不是暂停, 时长），用来断言上报口径。
    #[cfg(test)]
    ended: Vec<(bool, i64)>,
}

impl PlayReporter {
    pub fn new(settings: Settings) -> Self {
        let identity = identity_for(&settings);
        Self {
            settings,
            identity,
            current: None,
            records: Vec::new(),
            last_observe: Instant::now(),
            was_playing: false,
            was_audible: false,
            #[cfg(test)]
            ended: Vec::new(),
            gate: None,
            ignore_through_load: None,
            emit: true,
        }
    }

    /// 单测用：状态机照常跑，但不发任何网络请求。
    #[cfg(test)]
    pub fn silent(settings: Settings) -> Self {
        let mut reporter = Self::new(settings);
        reporter.emit = false;
        reporter
    }

    /// 账号信息就绪后补上 `user_id`（埋点用它归属到账号）。
    pub fn set_user_id(&mut self, user_id: impl Into<String>) {
        self.identity.user_id = user_id.into();
    }

    /// 设置变更时同步（设备指纹 / 签名器地址可能变）。
    pub fn apply_settings(&mut self, settings: Settings) {
        self.identity.device_id = settings.device_id.trim().to_string();
        self.settings = settings;
    }

    /// 换账号：清掉当前曲目、历史记录和播放状态，换成新账号的设置。
    ///
    /// 登录成功和登出都走这里；新账号的 `user_id` 等账号信息读回后再补。
    /// `forget_seq_target` 是引擎这次的忘掉请求序号
    /// （`PlaybackEngine::stop_and_forget` 的返回值）：音频线程处理完 Stop 后
    /// 快照里的 `forget_seq` 才追到它，到点前喂来的曲目一律忽略。两个计数
    /// 必须一一对应——命令要是可能被丢掉，闸门会提前开。
    pub fn reset_identity(&mut self, settings: Settings, forget_seq_target: u64) {
        self.clear_identity(settings);
        self.gate = Some(IdentityGate {
            until_forget_seq: forget_seq_target,
            deadline: Instant::now() + IDENTITY_GATE_TIMEOUT,
        });
    }

    /// 热换号不停止当前播放。等新账号的第一首装载完成再开始上报。
    pub fn reset_while_playing(&mut self, settings: Settings, last_load: u64) {
        self.clear_identity(settings);
        self.ignore_through_load = Some(last_load);
    }

    fn clear_identity(&mut self, settings: Settings) {
        self.identity = identity_for(&settings);
        self.settings = settings;
        self.current = None;
        self.records.clear();
        self.was_playing = false;
        self.was_audible = false;
        self.last_observe = Instant::now();
        self.gate = None;
        self.ignore_through_load = None;
    }

    /// 喂一拍播放快照（UI 心跳热档 200ms、空闲档 1s）。
    pub fn observe(&mut self, snapshot: &PlaybackSnapshot) {
        self.observe_at(snapshot, Instant::now());
    }

    /// 同上，但由调用方给定时刻（单测注入时间）。
    pub fn observe_at(&mut self, snapshot: &PlaybackSnapshot, now: Instant) {
        let delta_ms = now
            .saturating_duration_since(self.last_observe)
            .as_millis()
            .min(MAX_TICK_MS as u128) as i64;
        self.last_observe = now;

        if let Some(last_load) = self.ignore_through_load {
            if snapshot.load_seq <= last_load {
                return;
            }
            self.ignore_through_load = None;
        }

        // 0) 换身份后的观察闸门：等引擎确认 Stop 落地（`forget_seq` 到位）再收曲。
        //    到点前快照里的曲目都可能是排队旧装载写回的残留；空拍也证明不了
        //    Stop 已处理。引擎迟迟不确认时只兜底放行一次，避免上报一直停摆。
        if let Some(gate) = self.gate {
            let confirmed = snapshot.forget_seq >= gate.until_forget_seq;
            if !confirmed {
                if now < gate.deadline {
                    return;
                }
                let current = snapshot.forget_seq.to_string();
                let target = gate.until_forget_seq.to_string();
                log_event(
                    LogLevel::Warn,
                    LogTopic::Report,
                    "identity_gate_timeout",
                    &[
                        ("forget_seq", current.as_str()),
                        ("target", target.as_str()),
                    ],
                );
            }
            self.gate = None;
            if !confirmed {
                return;
            }
        }

        // 1) 曲目变化：结束上一首，开始新的一首。
        // 「这一拍在不在出声」比「在不在播」严格：重连窗口里界面显示在播但没有声音。
        let audible = snapshot.playing && !snapshot.recovering;
        let snapshot_id = snapshot.track_id.trim();
        let current_id = self.current.as_ref().map(|c| c.track_id.as_str());
        let track_changed = current_id != Some(snapshot_id);
        if track_changed {
            if let Some(mut previous) = self.current.take() {
                // 本拍的时长属于上一首，不能算到新曲目头上；
                // 上一拍还在重连窗口（没出声）就不加这一截。
                if self.was_audible {
                    previous.played_ms = previous.played_ms.saturating_add(delta_ms);
                }
                let reason = if previous.finished {
                    PlayEndReason::Finished
                } else {
                    PlayEndReason::Next
                };
                self.remember(previous.clone());
                self.report_end(previous, reason);
            }
            if !snapshot_id.is_empty() {
                let duration = if snapshot.duration_seconds > 0.0 {
                    snapshot.duration_seconds
                } else {
                    0.0
                };
                let media = MediaRef::track(snapshot_id);
                self.spawn_start(media);
                self.current = Some(CurrentPlay {
                    track_id: snapshot_id.to_string(),
                    media_type: "track".to_string(),
                    duration_seconds: duration,
                    played_ms: 0,
                    progress_reported: false,
                    finished: false,
                });
            }
        }

        // 2) 计时 + 首次进度。
        let mut progress_to_report = None;
        if let Some(current) = self.current.as_mut() {
            if snapshot.duration_seconds > 0.0 {
                current.duration_seconds = snapshot.duration_seconds;
            }
            // 切曲那一拍上面已经把时长记给上一首了，这里不再重复计。
            // 设备失效后的自动重连窗口界面仍显示在播，但没声音，不能算收听时长。
            if audible && !track_changed {
                current.played_ms = current.played_ms.saturating_add(delta_ms);
            }
            if snapshot.playing
                && !current.progress_reported
                && snapshot.position_seconds > PROGRESS_THRESHOLD_SECONDS
            {
                current.progress_reported = true;
                progress_to_report = Some((
                    current.track_id.clone(),
                    snapshot.position_seconds,
                    current.duration_seconds,
                ));
            }
            if snapshot.finished {
                current.finished = true;
            }
        }
        if let Some((track_id, progress, duration)) = progress_to_report {
            self.spawn_progress(MediaRef::track(track_id), progress, duration);
        }

        // 3) 「播放 → 暂停」：上报一次时长（官方 `audio_over` / `pause`）。
        if self.was_playing && !snapshot.playing {
            let ended = self
                .current
                .as_ref()
                .filter(|current| !current.finished && current.played_ms > 0)
                .cloned();
            if let Some(current) = ended {
                self.report_end(current, PlayEndReason::Pause);
            }
        }
        self.was_playing = snapshot.playing;
        self.was_audible = audible;
    }

    /// 内存里当前曲目的已播放毫秒（测试 / 诊断用）。
    pub fn played_ms(&self) -> i64 {
        self.current.as_ref().map(|c| c.played_ms).unwrap_or(0)
    }

    /// 当前曲目是否已上报过首次进度。
    pub fn progress_reported(&self) -> bool {
        self.current
            .as_ref()
            .map(|c| c.progress_reported)
            .unwrap_or(false)
    }

    /// 拼推荐流 / 电台请求里的 `played_media`：当前曲目实时毫秒 + 历史记录（最近在前）。
    ///
    /// 这是官方上报听歌时长的真正通道（`getMediaPlayed`）。
    pub fn played_media(&self) -> Vec<MediaPlayed> {
        let mut out: Vec<MediaPlayed> = Vec::new();
        if let Some(current) = &self.current {
            if current.played_ms > 0 {
                out.push(MediaPlayed::played(
                    current.track_id.clone(),
                    current.media_type.clone(),
                    current.duration_seconds.round() as i64,
                    current.played_ms,
                ));
            }
        }
        for record in self.records.iter().rev() {
            out.push(MediaPlayed::played(
                record.media_id.clone(),
                record.media_type.clone(),
                record.duration_seconds,
                record.played_ms,
            ));
        }
        out.truncate(MAX_PLAYED_MEDIA);
        out
    }

    /// 记录一首已结束的播放（只留有播放量的）。
    fn remember(&mut self, current: CurrentPlay) {
        if current.played_ms <= 0 {
            return;
        }
        self.records.push(PlayedRecord {
            media_id: current.track_id,
            media_type: current.media_type,
            duration_seconds: current.duration_seconds.round() as i64,
            played_ms: current.played_ms,
        });
        let overflow = self.records.len().saturating_sub(MAX_RECORDS);
        if overflow > 0 {
            self.records.drain(0..overflow);
        }
    }

    fn report_end(&mut self, current: CurrentPlay, reason: PlayEndReason) {
        #[cfg(test)]
        self.ended
            .push((matches!(reason, PlayEndReason::Pause), current.played_ms));
        let finished = current.finished;
        let media = MediaRef::track(current.track_id);
        self.spawn_duration(
            media,
            current.played_ms,
            current.duration_seconds,
            reason,
            finished,
        );
    }

    // -- 后台线程：构造 Session → 调 libresoda ------------------------------------

    fn spawn_start(&self, media: MediaRef) {
        if !self.emit {
            return;
        }
        let settings = self.settings.clone();
        let identity = self.identity.clone();
        spawn(settings, move |soda| {
            let effective = effective_identity(soda, &identity);
            log_report("identity", &media.id, &identity_log_text(&effective));
            // 写「最近播放」：手机 / 其它端的历史播放读的就是这条
            // （`append_recently_played_media`，与埋点/播放计数是不同接口）。
            log_report(
                "recent",
                &media.id,
                &describe(soda.append_recently_played_media(std::slice::from_ref(&media))),
            );
            log_report(
                "start",
                &media.id,
                &describe(soda.report_play_start(&effective, &media)),
            );
            // 播放计数（业务接口）；签名服务没配时失败，忽略即可。
            log_report(
                "action",
                &media.id,
                &describe(soda.report_play_action(&PlayAction::track(media.id.clone()))),
            );
        });
    }

    fn spawn_progress(&self, media: MediaRef, progress: f64, duration: f64) {
        if !self.emit {
            return;
        }
        let settings = self.settings.clone();
        let identity = self.identity.clone();
        spawn(settings, move |soda| {
            log_report(
                "progress",
                &media.id,
                &describe(soda.report_play_progress(
                    &effective_identity(soda, &identity),
                    &media,
                    progress,
                    duration,
                    true,
                )),
            );
        });
    }

    fn spawn_duration(
        &self,
        media: MediaRef,
        played_ms: i64,
        duration: f64,
        reason: PlayEndReason,
        finished: bool,
    ) {
        if !self.emit {
            return;
        }
        let settings = self.settings.clone();
        let identity = self.identity.clone();
        spawn(settings, move |soda| {
            // sodam 暂不分前后台，全部记为前台。
            log_report(
                "duration",
                &media.id,
                &describe(soda.report_play_duration(
                    &effective_identity(soda, &identity),
                    &media,
                    played_ms,
                    duration,
                    reason,
                    played_ms,
                    0,
                    finished,
                )),
            );
        });
    }
}

/// 从设置里取出上报用的初始身份（`user_id` 等账号信息要等账号信息读回来再补）。
fn identity_for(settings: &Settings) -> ApplogIdentity {
    ApplogIdentity {
        device_id: settings.device_id.trim().to_string(),
        os_name: std::env::consts::OS.to_string(),
        ..Default::default()
    }
}

/// 用 `Soda` 里的设备指纹补齐身份（调用方只保证 `device_id` / `user_id` 有值）。
fn effective_identity(soda: &Soda, identity: &ApplogIdentity) -> ApplogIdentity {
    let mut effective = ApplogIdentity::from_soda(soda);
    effective.user_id = identity.user_id.clone();
    if effective.device_id.trim().is_empty() {
        effective.device_id = identity.device_id.clone();
    }
    if !identity.app_version.trim().is_empty() {
        effective.app_version = identity.app_version.clone();
    }
    effective
}

/// 给日志用的上报结果描述（`report` 话题的 DEBUG 行），带上服务端回包摘要。
fn describe(result: libresoda::Result<serde_json::Value>) -> String {
    match result {
        Ok(value) => {
            let text = value.to_string();
            let text: String = if text.chars().count() > 180 {
                format!("{}…", text.chars().take(180).collect::<String>())
            } else {
                text
            };
            format!("ok {text}")
        }
        Err(err) => format!("err {err}"),
    }
}

/// 身份日志不记账号 ID 和设备指纹，只留非敏感的运行环境信息。
fn identity_log_text(identity: &ApplogIdentity) -> String {
    format!("os={:?} app={:?}", identity.os_name, identity.app_version)
}

fn log_report(kind: &str, track_id: &str, result: &str) {
    log_event(
        LogLevel::Debug,
        LogTopic::Report,
        "report_result",
        &[("kind", kind), ("track_id", track_id), ("result", result)],
    );
}

/// 在后台线程里构造会话并执行上报；失败只记录，不影响播放。
fn spawn<F>(settings: Settings, f: F)
where
    F: FnOnce(&Soda) + Send + 'static,
{
    let _ = std::thread::Builder::new()
        .name("sodam-report".to_string())
        .spawn(move || {
            let session = Session::new(settings);
            f(session.soda());
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn snapshot(track: &str, position: f64, playing: bool) -> PlaybackSnapshot {
        PlaybackSnapshot {
            track_id: track.to_string(),
            duration_seconds: 120.0,
            position_seconds: position,
            playing,
            ..Default::default()
        }
    }

    fn snapshot_at_seq(track: &str, forget_seq: u64) -> PlaybackSnapshot {
        PlaybackSnapshot {
            track_id: track.to_string(),
            duration_seconds: 120.0,
            playing: true,
            forget_seq,
            ..Default::default()
        }
    }

    fn empty_at_seq(forget_seq: u64) -> PlaybackSnapshot {
        PlaybackSnapshot {
            forget_seq,
            ..Default::default()
        }
    }

    fn gate_target(reporter: &PlayReporter) -> Option<u64> {
        reporter.gate.map(|gate| gate.until_forget_seq)
    }

    #[test]
    fn accumulates_played_time_while_playing() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        reporter.observe_at(&snapshot("a", 2.0, true), t0 + Duration::from_millis(2000));
        assert_eq!(reporter.played_ms(), 2000);
    }

    #[test]
    fn recovery_time_is_not_counted_as_listening() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        assert_eq!(reporter.played_ms(), 1000);

        // 设备失效后自动重连 3 秒：界面仍显示在播，但没声音，不能算收听时长。
        let mut recovering = snapshot("a", 1.0, true);
        recovering.recovering = true;
        reporter.observe_at(&recovering, t0 + Duration::from_millis(4000));
        assert_eq!(reporter.played_ms(), 1000, "重连窗口不能计进收听时长");

        // 接上后继续计。
        reporter.observe_at(&snapshot("a", 2.0, true), t0 + Duration::from_millis(5000));
        assert_eq!(reporter.played_ms(), 2000);
    }

    /// 重连窗口里点暂停：只上报真正听到的那一段。
    #[test]
    fn pause_during_recovery_reports_only_the_listened_time() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));

        let mut recovering = snapshot("a", 1.0, true);
        recovering.recovering = true;
        reporter.observe_at(&recovering, t0 + Duration::from_millis(4000));
        assert!(
            reporter.ended.is_empty(),
            "重连窗口本身不该被当成一次暂停上报"
        );

        let mut paused = snapshot("a", 1.0, false);
        paused.recovering = true;
        reporter.observe_at(&paused, t0 + Duration::from_millis(4500));
        assert_eq!(
            reporter.ended,
            vec![(true, 1000)],
            "暂停上报只算真正听到的 1 秒，没声音的 3 秒不算"
        );
    }

    /// 本来没在播就进了重连窗口：不计时，也不该冒出一条暂停上报。
    #[test]
    fn entering_recovery_without_playback_counts_nothing() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, false), t0);

        let mut recovering = snapshot("a", 0.0, true);
        recovering.recovering = true;
        reporter.observe_at(&recovering, t0 + Duration::from_millis(3000));
        assert_eq!(reporter.played_ms(), 0, "没出声的重连窗口不计收听时长");
        assert!(reporter.ended.is_empty(), "没播过就没有暂停可上报");
    }

    /// 从重连窗口里切歌：重连那几秒不能算给上一首。
    #[test]
    fn track_change_out_of_recovery_does_not_add_the_window() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));

        let mut recovering = snapshot("a", 1.0, true);
        recovering.recovering = true;
        reporter.observe_at(&recovering, t0 + Duration::from_millis(4000));

        reporter.observe_at(&snapshot("b", 0.0, true), t0 + Duration::from_millis(4500));
        let previous = reporter.records.last().expect("上一首应该被记住");
        assert_eq!(
            previous.played_ms, 1000,
            "上一首只算真正听到的 1 秒，重连那 3 秒不算"
        );
        assert_eq!(reporter.played_ms(), 0, "新曲从头计");
    }

    #[test]
    fn paused_time_is_not_counted() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        // 暂停 5 秒
        reporter.observe_at(&snapshot("a", 1.0, false), t0 + Duration::from_millis(6000));
        assert_eq!(reporter.played_ms(), 1000);
        // 恢复播放 1 秒
        reporter.observe_at(&snapshot("a", 2.0, true), t0 + Duration::from_millis(7000));
        assert_eq!(reporter.played_ms(), 2000);
    }

    #[test]
    fn progress_reported_once_after_threshold() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        assert!(!reporter.progress_reported());
        reporter.observe_at(&snapshot("a", 0.2, true), t0 + Duration::from_millis(200));
        assert!(!reporter.progress_reported(), "低于阈值不上报");
        reporter.observe_at(&snapshot("a", 1.2, true), t0 + Duration::from_millis(1200));
        assert!(reporter.progress_reported());
    }

    #[test]
    fn track_change_resets_played_time() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        reporter.observe_at(&snapshot("a", 2.0, true), t0 + Duration::from_millis(2000));
        reporter.observe_at(&snapshot("a", 3.0, true), t0 + Duration::from_millis(3000));
        assert_eq!(reporter.played_ms(), 3000);
        reporter.observe_at(&snapshot("b", 0.0, true), t0 + Duration::from_millis(3000));
        assert_eq!(reporter.played_ms(), 0, "换曲后重新计时");
    }

    #[test]
    fn played_media_reports_recent_with_millis() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        reporter.observe_at(&snapshot("a", 2.0, true), t0 + Duration::from_millis(2000));
        // 换到 b：a 进入历史记录（3s），b 为当前
        reporter.observe_at(&snapshot("b", 0.0, true), t0 + Duration::from_millis(3000));
        reporter.observe_at(&snapshot("b", 1.0, true), t0 + Duration::from_millis(4000));
        let played = reporter.played_media();
        assert_eq!(played.len(), 2);
        // 最近在前：b（当前）在 a（历史）之前
        assert_eq!(played[0].media_id, "b");
        assert_eq!(played[0].played_ms, 1000);
        assert_eq!(played[1].media_id, "a");
        assert_eq!(played[1].played_ms, 3000);
        assert_eq!(played[1].duration_seconds, 120);
    }

    #[test]
    fn identity_log_keeps_ids_out() {
        let identity = ApplogIdentity {
            user_id: "u-123".into(),
            device_id: "FP-MUST-NOT-LEAK".into(),
            os_name: "test-os".into(),
            ..Default::default()
        };

        let text = identity_log_text(&identity);
        assert!(text.contains("test-os"));
        assert!(!text.contains("u-123"));
        assert!(!text.contains("FP-MUST-NOT-LEAK"));
        assert!(!text.contains("user_id"));
        assert!(!text.contains("device_id"));
    }

    #[test]
    fn hot_switch_ignores_retained_and_already_queued_audio() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let start = Instant::now();
        for (tick, id) in ["first", "first", "old", "old"].into_iter().enumerate() {
            reporter.observe_at(
                &snapshot(id, 1.0, true),
                start + Duration::from_secs(tick as u64),
            );
        }
        assert!(!reporter.played_media().is_empty());
        reporter.reset_while_playing(Settings::default(), 4);
        assert!(reporter.played_media().is_empty());
        for seq in [3, 4, 4] {
            let mut old = snapshot("old", 30.0, true);
            old.load_seq = seq;
            reporter.observe(&old);
            assert!(reporter.current.is_none());
        }
        let mut new = snapshot("new", 0.0, true);
        new.load_seq = 5;
        reporter.observe(&new);
        assert_eq!(reporter.current.unwrap().track_id, "new");
    }

    #[test]
    fn reset_identity_clears_current_and_history() {
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        reporter.observe_at(&snapshot("a", 2.0, true), t0 + Duration::from_millis(2000));
        // 换到 b：a 进历史，b 成为当前曲目。
        reporter.observe_at(&snapshot("b", 0.0, true), t0 + Duration::from_millis(3000));
        reporter.observe_at(&snapshot("b", 1.0, true), t0 + Duration::from_millis(4000));
        assert_eq!(reporter.played_media().len(), 2, "换号前历史和当前曲目都在");
        reporter.set_user_id("user-a");
        assert_eq!(reporter.identity.user_id, "user-a");

        let settings = Settings {
            cookie: "sessionid_ss=b".to_string(),
            device_id: "device-b".to_string(),
            ..Default::default()
        };
        reporter.reset_identity(settings, 7);

        assert!(reporter.current.is_none(), "当前曲目要清掉");
        assert!(reporter.records.is_empty(), "历史记录要清掉");
        assert!(reporter.played_media().is_empty(), "上报用的播放列表也要空");
        assert!(!reporter.was_playing, "旧账号的播放状态不能留下");
        assert!(!reporter.was_audible, "旧账号的出声状态不能留下");
        assert_eq!(reporter.played_ms(), 0);
        assert!(!reporter.progress_reported());
        assert_eq!(reporter.settings.cookie, "sessionid_ss=b", "要换上新设置");
        assert_eq!(reporter.identity.device_id, "device-b");
        assert!(
            reporter.identity.user_id.is_empty(),
            "旧账号的 user_id 不能留下"
        );
        assert_eq!(gate_target(&reporter), Some(7), "闸门等 Stop 落地");

        // Stop 还没落地（序号停在 6）：队列里的旧装载把 a 写回快照，
        // 这一拍不能把 a 认成新账号的播放。
        reporter.observe_at(&snapshot_at_seq("a", 6), t0 + Duration::from_millis(5000));
        assert!(reporter.current.is_none(), "Stop 落地前旧曲目不能起报");
        assert!(reporter.played_media().is_empty(), "旧曲目不能进历史");

        // Stop 落地：快照清空、序号推到 7——闸门翻开。
        reporter.observe_at(&empty_at_seq(7), t0 + Duration::from_millis(6000));
        assert!(reporter.gate.is_none(), "序号到位要翻开闸门");

        // 新账号开始听：上一账号的 a / b 都不许回来，之前攒的时长也不能带
        // 过来。空档也算不进新账号——切曲那一拍的 delta 只记给上一首，而上一首
        // 已被清空（没有落点），新曲从 0 起算；超长单拍另有 MAX_TICK_MS 截断。
        let t_new = t0 + Duration::from_millis(35_000);
        reporter.observe_at(&snapshot("c", 0.0, true), t_new);
        reporter.observe_at(
            &snapshot("c", 1.0, true),
            t_new + Duration::from_millis(1000),
        );
        let played = reporter.played_media();
        assert_eq!(played.len(), 1, "新账号只有新曲这一条，a/b 不能翻出来");
        assert_eq!(played[0].media_id, "c");
        assert_eq!(
            played[0].played_ms, 1000,
            "换号前攒的时长不能算给新账号，c 只记这一拍"
        );
    }

    #[test]
    fn reset_gate_waits_for_engine_forget_confirmation() {
        // 线上顺序：reset → UI 线程同步清出空拍 → 队列里的旧 Load 写回旧曲目
        // → Stop 落地。空拍不能当作 Stop 已处理的证据，否则旧曲目会被按
        // 新账号重新起报。
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.observe_at(&snapshot("a", 1.0, true), t0 + Duration::from_millis(1000));
        reporter.reset_identity(Settings::default(), 1);
        assert_eq!(gate_target(&reporter), Some(1), "重置要拉起观察闸门");

        // UI 线程同步清完、音频线程还没处理 Stop：空拍不能翻开闸门。
        reporter.observe_at(&empty_at_seq(0), t0 + Duration::from_millis(2000));
        assert_eq!(gate_target(&reporter), Some(1), "Stop 未落地时空拍不能开闸");

        // 旧装载把 "a" 写回快照，闸门仍然关着。
        reporter.observe_at(&snapshot_at_seq("a", 0), t0 + Duration::from_millis(3000));
        assert!(
            reporter.current.is_none(),
            "闸门关着时旧曲目不能被认成新账号的新播放"
        );
        assert!(
            reporter.played_media().is_empty(),
            "闸门关着时旧曲目不能进历史"
        );

        // Stop 落地，序号推进到 1——闸门翻开。
        reporter.observe_at(&empty_at_seq(1), t0 + Duration::from_millis(4000));
        assert!(reporter.gate.is_none());

        // 之后新账号的歌正常走账。
        reporter.observe_at(&snapshot("b", 0.0, true), t0 + Duration::from_millis(5000));
        reporter.observe_at(&snapshot("b", 1.0, true), t0 + Duration::from_millis(6000));
        let played = reporter.played_media();
        assert_eq!(played.len(), 1, "闸门翻开后只认新账号的曲目");
        assert_eq!(played[0].media_id, "b");
        assert_eq!(played[0].played_ms, 1000);
    }

    #[test]
    fn reset_gate_times_out_if_engine_never_confirms() {
        // 引擎不推进序号（锁坏了 / 线程卡死）时不能永久关闸，否则换号后
        // 所有播放上报都静默丢失。超时那一拍只放行、不认曲，下一拍恢复。
        let mut reporter = PlayReporter::silent(Settings::default());
        let t0 = Instant::now();
        reporter.observe_at(&snapshot("a", 0.0, true), t0);
        reporter.reset_identity(Settings::default(), 1);

        reporter.observe_at(&snapshot_at_seq("a", 0), t0 + Duration::from_secs(10));
        assert!(reporter.gate.is_none(), "超时后闸门必须翻开，不能永久静默");
        assert!(
            reporter.current.is_none(),
            "超时那一拍只放行，不把残留曲目认成新播放"
        );

        reporter.observe_at(&snapshot("b", 0.0, true), t0 + Duration::from_secs(11));
        assert_eq!(
            reporter.current.as_ref().map(|c| c.track_id.as_str()),
            Some("b"),
            "超时放行后新账号的播放要能恢复上报"
        );
    }
}
