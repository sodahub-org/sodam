//! 播放引擎：用 rodio 播放 libresoda 解密后的本地文件。
//!
//! 设计：`MixerDeviceSink` 在 rodio 中不是 `Send`，所以**音频对象全部留在专属线程**，
//! UI 侧只通过命令通道操作、通过 `Arc<Mutex<PlaybackSnapshot>>` 读状态。
//!
//! 没有可用音频设备时**不 panic**：把错误写进快照，界面照常能跑（用户可能没接耳机）。
//!
//! **跟随系统默认输出设备**：Windows(WASAPI)、macOS(CoreAudio) 下流在创建时就跟设备
//! 绑死，切换默认设备（音响 → USB 耳机）对已开的流无效，必须重建；否则要重启应用才生效。
//! 播放线程每 2 秒探测一次默认设备 ID，变化时换新输出并从原位置续播。
//! Linux 优先使用原生 PipeWire 输出；不可用时回退到 cpal ALSA `default`。
//! ALSA 后端恒返回 `default` 单一设备，且 PipeWire/WirePlumber 会把现有流
//! 自动迁到新的默认节点，因此探测天然不触发 —— 行为与修复前一致。
//!
//! **设备失效自动重连**：拔耳机、切虚拟声卡（FxSound 这类）时，WASAPI 会让已经打开的流
//! 直接失效，cpal 报 `DeviceNotAvailable` / `StreamInvalidated`。播放线程记下这一刻的
//! 位置与暂停态，按有界退避拿当前默认设备重建输出、从原位置续播；只有重试用尽或接不回去
//! 才落回「报错、等用户重试」。轮询只覆盖「旧设备还活着、默认设备换了」，失效这条路径
//! 得靠这里接住。

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use crate::eq::{EqControl, EqSettings, EqSnapshot, EqSource};
use crate::log_outlet::{log_event, LogLevel, LogTopic};
use crate::models::TrackItem;
use crate::session::CachedTrack;
use rodio::Source as _;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(all(target_os = "linux", feature = "pipewire"))]
use crate::pipewire_output;

// 错误文案约定：描述「用户现在能做什么」，不复述驱动/解码器原文；
// 技术原文一律进日志。文案不许承诺引擎没在做的事——「正在重新获取」就不实：
// 本地文件失效之后没有任何自动重取，要用户按下播放才会重新取流。
const TRACK_FILE_UNREADABLE: &str = "这首歌的文件读不出来，请重新播放。";
const AUDIO_DEVICE_UNAVAILABLE: &str = "音频设备不可用，请重新播放。";
/// 设备失效后自动重连没接上时的文案。改它要同步 `crates/sodam/src/ui/i18n.rs`
/// 的 `engine_error` 那张表（没测试守着）。
const AUDIO_OUTPUT_LOST: &str = "音频输出中断了。";
/// 音频线程已退出时的兜底文案。改它要同步 `crates/sodam/src/ui/i18n.rs` 的
/// `engine_error` 那张表（没测试守着）；结尾不带句号。
const AUDIO_THREAD_GONE: &str = "音频线程已退出，请重启应用";

/// 播放器状态快照（UI 每帧读这个，加锁时间极短）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaybackSnapshot {
    pub track_id: String,
    pub title: String,
    pub playing: bool,
    /// 设备失效后正在自动重连：界面仍显示「在播」，但这段时间没有声音。
    /// 播放记录据此把重连窗口排除在收听时长之外。
    pub recovering: bool,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub volume: f32,
    /// 当前曲目**实际拉到的流**音质（例：`无损 871k`）。
    pub quality: String,
    /// 实际档位分数（与取流筛选同一刻度）；`None` = 未知（旧缓存没记）。
    ///
    /// 界面拿它和用户选的意图比较得出「是否相符」（低于或高于所选）——结论不落盘，每次现算。
    pub quality_rank: Option<i64>,
    /// 当前曲目是不是**试听片段**（不是整曲流）。界面用它显示持续标识，
    /// 不再从 `quality` 字符串里猜——「三十秒就切歌」的真相只能在这里表达。
    pub preview: bool,
    /// 最近一次错误（设备不可用、解码失败…），UI 直接展示
    pub error: String,
    /// 这条错误只是暂时性输出问题（重配失败/暂时没有设备），输出恢复后可清掉。
    pub(crate) error_keep_playing: bool,
    /// 错误序号：每次写入或清除错误 +1，暂停时也能让心跳发现新错误。
    /// 只给心跳比新旧；别拿整份快照做相等判断。
    pub error_seq: u64,
    /// 当前曲目是否已播完（UI 据此自动切下一首）
    pub finished: bool,
    /// 播完序号：每播完一次 +1。UI 用它做「处理过了吗」的判断 ——
    /// 之前用 track_id 比较，遇到循环同一首或 id 重复就会漏切。
    pub finished_seq: u64,
    /// 跳转序号：每次 seek 请求 +1。UI 用它丢弃 seek 之前积压的完成事件。
    pub seek_seq: u64,
    /// seek 请求已被登记、但音频线程还没处理完。此窗口内不能上报播完，
    /// 否则会消费一个完成后又自动切到下一首。
    pub(crate) seek_pending: bool,
    /// 最近处理完的装载请求（成功/失败都会更新），UI 不再只用 track_id 判断完成。
    pub load_seq: u64,
    /// 「忘掉曲目」落地的序号：音频线程处理 `Stop { forget: true }` 时 +1，
    /// 音频线程已退出（发送失败）时由 `stop_and_forget` 当场推进。
    /// 上报器见到它到位才恢复收曲，证明排在 Stop 之前的装载都已处理完。
    pub(crate) forget_seq: u64,
    /// 已发起的「忘掉曲目」请求数：`stop_and_forget` 每调一次 +1，
    /// 作为上报器闸门的目标序号。
    pub(crate) forget_requested: u64,
}

impl PlaybackSnapshot {
    /// 当前快照是否已有曲目身份。
    pub fn has_track(&self) -> bool {
        !self.track_id.is_empty()
    }

    /// 播放进度比例（0.0~1.0），时长未知时返回 0。
    pub fn progress_fraction(&self) -> f32 {
        if self.duration_seconds <= 0.0 {
            return 0.0;
        }
        (self.position_seconds / self.duration_seconds).clamp(0.0, 1.0) as f32
    }

    /// 当前播放位置 `mm:ss`。
    pub fn position_label(&self) -> String {
        format_seconds(self.position_seconds)
    }

    /// 总时长 `mm:ss`。
    pub fn duration_label(&self) -> String {
        format_seconds(self.duration_seconds)
    }

    /// `mm:ss / mm:ss` 形式的进度文案。
    pub fn progress_label(&self) -> String {
        format!("{} / {}", self.position_label(), self.duration_label())
    }
}

/// 流错误分两类：设备没了可以换当前默认设备重连；其余按原行为停机报错。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamFailure {
    /// 设备被拔出 / 换掉了（`DeviceNotAvailable` / `StreamInvalidated`）：
    /// 当前输出已经不可用，但换当前默认设备还能接着播。
    DeviceLost,
    /// 其他后端错误：没有可安全重连的路径，按原有行为停机报错。
    Fatal,
}

pub(crate) type OutputErrors = Arc<Mutex<Option<StreamFailure>>>;

/// 实际出声的输出实现；`Rodio` 是 rodio/cpal sink，`PipeWire` 是 Linux 原生流。
/// Rodio sink 字段只用于保活系统流。
enum OutputSink {
    Rodio(#[allow(dead_code)] rodio::MixerDeviceSink),
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    PipeWire(crate::pipewire_output::PipeWireSink),
}

/// 音频输出句柄：系统流由 `_sink` 保活，只留 `Mixer` 会让声音立刻停掉。
///
/// 包一层是为了测试：没有声卡的 CI 也能塞一个「只有 mixer、没有系统流」的输出，
/// 把装载成功这条路径跑到。
pub(crate) struct AudioOutput {
    mixer: rodio::mixer::Mixer,
    _sink: Option<OutputSink>,
    /// 开流前选中的默认设备 id，用来对齐轮询基线；`open_sink_or_fallback()` 可能
    /// 落到别的设备，所以别当它是实际出声的设备。
    selected_device_id: Option<String>,
}

impl AudioOutput {
    fn latency(&self) -> std::time::Duration {
        match &self._sink {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Some(OutputSink::PipeWire(sink)) => sink.latency(),
            _ => std::time::Duration::ZERO,
        }
    }

    fn from_sink(sink: rodio::MixerDeviceSink, selected_device_id: Option<String>) -> Self {
        Self {
            mixer: sink.mixer().clone(),
            _sink: Some(OutputSink::Rodio(sink)),
            selected_device_id,
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) fn from_pipe_wire(
        sink: crate::pipewire_output::PipeWireSink,
        mixer: rodio::mixer::Mixer,
        selected_device_id: Option<String>,
    ) -> Self {
        Self {
            mixer,
            _sink: Some(OutputSink::PipeWire(sink)),
            selected_device_id,
        }
    }

    #[cfg(test)]
    fn detached_with_id(mixer: rodio::mixer::Mixer, selected_device_id: Option<String>) -> Self {
        Self {
            mixer,
            _sink: None,
            selected_device_id,
        }
    }

    fn mixer(&self) -> &rodio::mixer::Mixer {
        &self.mixer
    }

    fn selected_device_id(&self) -> Option<&str> {
        self.selected_device_id.as_deref()
    }
}

type OutputResult = Result<AudioOutput, rodio::DeviceSinkError>;

enum Command {
    Load {
        track: Box<TrackItem>,
        path: PathBuf,
        /// 这次实际拉到的流音质（显示用）
        quality: String,
        /// 实际档位分数（与意图比对用）
        quality_rank: Option<i64>,
        /// 这次拿到的是试听片段还是整曲
        preview: bool,
        lease: crate::cache::CacheLease,
        sequence: u64,
    },
    Toggle,
    Play,
    Pause,
    /// 停止播放；`forget` 为 true 时连快照里的曲目身份一起清掉。
    Stop {
        forget: bool,
    },
    SetVolume(f32),
    /// 设置页改变输出方式/采样率后，重建输出并从原位置续播。
    ReconfigureAudio,
    /// 跳转到指定秒数
    Seek {
        seconds: f64,
        track_id: String,
        load_seq: u64,
    },
}

/// 播放引擎句柄（可以在任意线程调用，内部只有发命令与读快照）。
pub struct PlaybackEngine {
    tx: Sender<Command>,
    snapshot: Arc<Mutex<PlaybackSnapshot>>,
    next_load: AtomicU64,
    eq: Arc<EqControl>,
}

impl Default for PlaybackEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackEngine {
    pub fn new() -> Self {
        Self::with_volume(1.0)
    }

    pub fn with_volume(saved_volume: f32) -> Self {
        Self::with_output(saved_volume, open_output, probe_default_output_id)
    }

    /// 不接真实音频设备：开设备与探测设备都直接失败，不碰硬件与 COM。
    ///
    /// Windows 上 cpal 的 COM 初始化/析构在进程退出时撞车，会把整个测试进程
    /// 带走（STATUS_ACCESS_VIOLATION）。sodam-core 的音频单测早就走这条缝，
    /// 应用层的测试也要用同一个。
    pub fn with_no_device(saved_volume: f32) -> Self {
        Self::with_output(
            saved_volume,
            |_| Err(rodio::DeviceSinkError::NoDevice),
            || None,
        )
    }

    // 单测注入故障输出与设备探测，不触碰硬件/COM；正式运行始终使用上面的真实实现。
    fn with_output(
        saved_volume: f32,
        open_output: impl FnMut(OutputErrors) -> OutputResult + Send + 'static,
        probe: impl FnMut() -> Option<String> + Send + 'static,
    ) -> Self {
        let (tx, rx) = channel();
        // 显式环境覆盖仍优先（静音开发测试），无覆盖时恢复用户保存的值。
        let initial_volume =
            initial_volume(saved_volume, std::env::var("SODAM_VOLUME").ok().as_deref());
        let snapshot = Arc::new(Mutex::new(PlaybackSnapshot {
            volume: initial_volume,
            ..Default::default()
        }));
        let state = snapshot.clone();
        let eq = Arc::new(EqControl::new());
        let thread_eq = eq.clone();
        let spawned = std::thread::Builder::new()
            .name("sodam-audio".to_string())
            .spawn(move || audio_thread(rx, state, thread_eq, open_output, probe));
        if let Err(err) = spawned {
            let detail = err.to_string();
            log_event(
                LogLevel::Error,
                LogTopic::Audio,
                "thread_spawn_failed",
                &[("detail", detail.as_str())],
            );
            if let Ok(mut snap) = snapshot.lock() {
                record_error(&mut snap, "音频播放没能启动，请重启应用。".to_string());
            }
        }
        Self {
            tx,
            snapshot,
            next_load: AtomicU64::new(1),
            eq,
        }
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.snapshot
            .lock()
            .map(|snap| snap.clone())
            .unwrap_or_default()
    }

    /// 当前曲目的身份与实际档位分数。只拷贝这两个字段，渲染路径不必克隆整份快照。
    ///
    /// 切歌装载期间，引擎快照可能还停留在上一首；调用方要先用 `track_id`
    /// 确认这份快照属于当前曲目，再拿 `quality_rank` 说话。
    pub fn quality_state(&self) -> (String, Option<i64>) {
        self.snapshot
            .lock()
            .map(|snap| (snap.track_id.clone(), snap.quality_rank))
            .unwrap_or_default()
    }

    /// 当前是否已有曲目身份；渲染路径判空用，不克隆 `track_id`。
    pub fn has_track(&self) -> bool {
        self.snapshot
            .lock()
            .map(|snap| snap.has_track())
            .unwrap_or(false)
    }

    /// 播放一个**已经下载并解密**到本地的文件。
    /// 装载并播放：`quality` 是这次实际拉到的流音质（显示用）。
    pub fn load(&self, track: TrackItem, cached: CachedTrack) -> u64 {
        let sequence = self.next_load.fetch_add(1, Ordering::Relaxed);
        self.send(Command::Load {
            track: Box::new(track),
            path: cached.path,
            quality: cached.quality,
            quality_rank: cached.quality_rank,
            preview: cached.preview,
            lease: cached.lease,
            sequence,
        });
        sequence
    }

    fn send(&self, command: Command) {
        if let Err(err) = self.tx.send(command) {
            let message = AUDIO_THREAD_GONE.to_string();
            if let Command::Load {
                track, sequence, ..
            } = err.0
            {
                load_failed(&self.snapshot, &track, sequence, message);
            } else {
                set_error(&self.snapshot, message);
            }
        }
    }

    pub fn toggle(&self) {
        self.send(Command::Toggle);
    }

    pub fn play(&self) {
        self.send(Command::Play);
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn stop(&self) {
        self.send(Command::Stop { forget: false });
        self.eq.clear_decoder_rate();
    }

    /// 停止播放，并把曲目身份和错误文案从快照里清掉（`stop` 只停音频，这些还留着）。
    ///
    /// 先发 Stop 再同步清快照：Stop 排在已有装载之后，音频线程处理完它才算
    /// 真正忘掉；同步清让发命令到处理之间心跳也读不到旧曲目。
    ///
    /// 返回这次忘掉的请求序号。音频线程处理 Stop 时把 `forget_seq` 推到它；
    /// 音频线程已退出（发送失败）则当场推进。上报器拿它当闸门，见到序号
    /// 到位才恢复收曲。用请求数发号：连续两次 reset 时，即使第一个 Stop
    /// 还没落地，第二个也会拿到更大的目标，不会被提前开闸。
    pub fn stop_and_forget(&self) -> u64 {
        let target = self
            .snapshot
            .lock()
            .map(|mut snap| {
                snap.forget_requested = snap.forget_requested.wrapping_add(1);
                snap.forget_requested
            })
            .unwrap_or(1);
        let sent = self.tx.send(Command::Stop { forget: true }).is_ok();
        self.eq.clear_decoder_rate();
        if let Ok(mut snap) = self.snapshot.lock() {
            clear_playback_state(&mut snap);
            if !sent {
                // 没有音频线程会来处理 Stop：忘掉在同步清里就算落地，
                // 顺手把「音频线程已退出」写给界面（上面那遍清会连错误一起清掉）。
                record_error(&mut snap, AUDIO_THREAD_GONE.to_string());
                snap.forget_seq = target;
            }
        }
        target
    }

    pub fn set_volume(&self, volume: f32) {
        if volume.is_finite() {
            self.send(Command::SetVolume(volume.clamp(0.0, 1.0)));
        }
    }

    /// 实时更新 EQ 参数（只取 `enabled` 与 `bands`）；不重建播放器、不重开输出。
    pub fn set_eq(&self, settings: &EqSettings) {
        self.eq.set_eq(settings);
    }

    /// 读取 EQ 回读快照（自动前级与 decoder 采样率；停止/播完后采样率为 0）；
    /// 无锁、不进 `PlaybackSnapshot`。
    pub fn eq_snapshot(&self) -> EqSnapshot {
        self.eq.snapshot()
    }

    /// 测试专用：读回控制块里的 `enabled` 与 10 段增益，确认 `set_eq` 已推入。
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn eq_control_params(&self) -> (bool, [f32; crate::eq::BAND_COUNT]) {
        self.eq.control_params()
    }

    /// 输出方式/采样率变化后重建音频输出；音频线程会复用当前续播点。
    pub fn reconfigure_audio(&self) {
        self.send(Command::ReconfigureAudio);
    }

    /// 跳转到指定秒数（越界会被引擎裁剪到 [0, 时长]）。
    pub fn seek(&self, seconds: f64) {
        self.request_seek(seconds, None);
    }

    /// 仅在指定曲目仍是同一次装载时定位，过期的歌词点击不改动快照。
    pub fn seek_for_track(&self, track_id: &str, load_seq: u64, seconds: f64) -> bool {
        self.request_seek(seconds, Some((track_id, load_seq)))
    }

    fn request_seek(&self, seconds: f64, expected: Option<(&str, u64)>) -> bool {
        if !seconds.is_finite() {
            return false;
        }
        let Ok(mut snap) = self.snapshot.lock() else {
            return false;
        };
        if !snap.has_track() {
            return false;
        }
        let mut seconds = seconds.max(0.0);
        if let Some((track_id, load_seq)) = expected {
            if snap.track_id != track_id
                || snap.load_seq != load_seq
                || snap.duration_seconds <= 0.0
            {
                return false;
            }
            seconds = seconds.min(snap.duration_seconds);
        }
        // 身份校验与失效完成事件共用一次加锁，不能让切歌插在两者之间。
        snap.seek_seq = snap.seek_seq.wrapping_add(1);
        snap.seek_pending = true;
        snap.finished = false;
        snap.position_seconds = seconds;
        let command = Command::Seek {
            seconds,
            track_id: snap.track_id.clone(),
            load_seq: snap.load_seq,
        };
        drop(snap);
        self.send(command);
        true
    }
}

fn record_error(snap: &mut PlaybackSnapshot, message: String) {
    snap.error = message;
    snap.error_keep_playing = false;
    snap.error_seq = snap.error_seq.wrapping_add(1);
    snap.playing = false;
    snap.finished = false;
    snap.recovering = false;
}

fn clear_error(snap: &mut PlaybackSnapshot) {
    snap.error_keep_playing = false;
    if !snap.error.is_empty() {
        snap.error.clear();
        snap.error_seq = snap.error_seq.wrapping_add(1);
    }
}

/// 输出重配成功后只收掉输出类提示，别把解码失败/装载失败一并抹了。
fn clear_nonfatal_error(state: &Arc<Mutex<PlaybackSnapshot>>) {
    if let Ok(mut snap) = state.lock() {
        if snap.error_keep_playing {
            clear_error(&mut snap);
        }
    }
}

fn set_error(state: &Arc<Mutex<PlaybackSnapshot>>, message: String) {
    if let Ok(mut snap) = state.lock() {
        record_error(&mut snap, message);
    }
}

/// 输出类错误：只写错误行，不改播放/完成状态。
/// 用于“设置已保存但切换失败、旧输出仍在播”或“暂时没有可用输出”的路径。
fn set_error_keep_playing(state: &Arc<Mutex<PlaybackSnapshot>>, message: String) {
    if let Ok(mut snap) = state.lock() {
        snap.error = message;
        snap.error_keep_playing = true;
        snap.error_seq = snap.error_seq.wrapping_add(1);
    }
}

/// 引擎侧的技术原文只进日志（`audio` 话题），
/// 界面拿到的 `message` 必须是不带驱动/解码器术语的一句人话。
fn log_engine_failure(context: &str, detail: impl std::fmt::Display) {
    let detail = detail.to_string();
    log_event(
        LogLevel::Warn,
        LogTopic::Audio,
        "engine_failure",
        &[("context", context), ("detail", detail.as_str())],
    );
}

fn initial_volume(saved: f32, override_value: Option<&str>) -> f32 {
    override_value
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(if saved.is_finite() { saved } else { 1.0 })
        .clamp(0.0, 1.0)
}

/// 清掉曲目身份和时长；播放进度由 `stop_playback_state` 归零。
fn forget_current_track(snap: &mut PlaybackSnapshot) {
    snap.track_id.clear();
    snap.title.clear();
    snap.quality.clear();
    snap.quality_rank = None;
    snap.preview = false;
    snap.duration_seconds = 0.0;
}

/// 停止时的播放态归零（曲目身份保留——普通 `stop` 后界面还要显示这首歌）。
fn stop_playback_state(snap: &mut PlaybackSnapshot) {
    snap.playing = false;
    snap.finished = false;
    snap.seek_pending = false;
    snap.recovering = false;
    snap.position_seconds = 0.0;
}

/// 停止播放态、清掉曲目身份/时长和错误文案（进度由 `stop_playback_state` 归零）。
///
/// UI 线程（`stop_and_forget`）和音频线程（`Stop { forget: true }`）共用的同一份。
fn clear_playback_state(snap: &mut PlaybackSnapshot) {
    stop_playback_state(snap);
    forget_current_track(snap);
    clear_error(snap);
}

fn load_failed(
    state: &Arc<Mutex<PlaybackSnapshot>>,
    track: &TrackItem,
    sequence: u64,
    message: String,
) {
    if let Ok(mut snap) = state.lock() {
        snap.track_id = track.id.clone();
        snap.title = track.title.clone();
        snap.load_seq = sequence;
        snap.position_seconds = 0.0;
        snap.duration_seconds = track.duration_seconds.max(0) as f64;
        snap.quality.clear();
        snap.quality_rank = None;
        snap.preview = false;
        record_error(&mut snap, message);
    }
}

fn sync_progress(
    state: &Arc<Mutex<PlaybackSnapshot>>,
    player: &rodio::Player,
    latency: std::time::Duration,
) {
    // 不拿快照锁调用 rodio，避免设备/解码器锁等待传染到 UI 的 snapshot()。
    // rodio 的 get_pos 是“已送进流”的位置，PipeWire 预填充会让它领先实际出声；扣掉设备前延迟。
    let position = (player.get_pos().as_secs_f64() - latency.as_secs_f64()).max(0.0);
    let playing = !player.is_paused() && !player.empty();
    if let Ok(mut snap) = state.lock() {
        // 新播放器在音频回调拉到第一帧之前 get_pos() 是 0；这时别用 0 盖掉快照里的
        // 目标位置（seek 目标 / 续播位置）。真正的 0 位置（新装载、seek 到 0）在快照
        // 里本来就是 0，不会被误跳过。输出死了位置会一直停在目标上，直到 15 秒
        // watchdog 报错。只跳过位置，playing 仍要立刻跟随暂停/播放。
        if position != 0.0 || snap.position_seconds <= 0.0 {
            snap.position_seconds = position;
        }
        snap.playing = playing;
    }
}

/// 曲目播完的收口：判定 + 写快照在同一把锁里做完，免得两把锁之间 UI 正好拖了进度条
/// （`seek()` 会同时置 `seek_pending`、清 `finished`），把播完事件漏过去。
///
/// 返回 `true` = 这一次上报了播完（`finished` / `finished_seq` 已写好）。
fn report_completion_if_needed(
    state: &Arc<Mutex<PlaybackSnapshot>>,
    empty: bool,
    finished_reported: bool,
) -> bool {
    let Ok(mut snap) = state.lock() else {
        return false;
    };
    if !should_report_completion(empty, finished_reported, snap.seek_pending) {
        return false;
    }
    snap.playing = false;
    snap.finished = true;
    snap.finished_seq = snap.finished_seq.wrapping_add(1);
    true
}

fn should_report_completion(empty: bool, finished_reported: bool, seek_pending: bool) -> bool {
    empty && !finished_reported && !seek_pending
}

/// 重配输出前先结清已经播完的曲目：否则 `follow_default_output` 会拿走空播放器，
/// 下一 tick 没有 `current` 可查，自动下一首的 `finished` 事件就丢了。
fn report_completion_before_reconfigure(
    player: &Option<rodio::Player>,
    state: &Arc<Mutex<PlaybackSnapshot>>,
    finished_reported: bool,
) -> bool {
    if player.as_ref().is_some_and(|current| current.empty()) {
        report_completion_if_needed(state, true, finished_reported) || finished_reported
    } else {
        finished_reported
    }
}

fn mark_seek_succeeded(state: &Arc<Mutex<PlaybackSnapshot>>, seconds: f64, playing: bool) {
    if let Ok(mut snap) = state.lock() {
        snap.seek_pending = false;
        snap.finished = false;
        snap.recovering = false;
        clear_error(&mut snap);
        snap.position_seconds = seconds;
        snap.playing = playing;
    }
}

fn mark_seek_failed(state: &Arc<Mutex<PlaybackSnapshot>>, message: String) {
    if let Ok(mut snap) = state.lock() {
        snap.seek_pending = false;
        record_error(&mut snap, message);
    }
}

/// 把解码器包进 EQ 级；`Command::Load` 与 `rebuild_player_at` 都走这里。
fn wrap_decoder<S>(decoder: S, eq: &Arc<EqControl>) -> EqSource<S>
where
    S: rodio::Source<Item = f32> + Send + 'static,
{
    EqSource::new(decoder, eq.clone())
}

/// 从缓存文件重新建立播放器，并恢复到指定位置。
///
/// 已播完的 rodio source 是不可逆的：`try_seek()` 会返回 `Ok` 但不会移动。
/// 所以 seek 失败/源已结束时必须重新打开解码器，不能继续复用旧 `Player`。
fn rebuild_player_at(
    mixer: &rodio::mixer::Mixer,
    path: &std::path::Path,
    position: std::time::Duration,
    volume: f32,
    paused: bool,
    eq: &Arc<EqControl>,
) -> Result<rodio::Player, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) => {
            log_engine_failure("重新打开音频文件失败", &err);
            return Err(TRACK_FILE_UNREADABLE.to_string());
        }
    };
    // 使用 TryFrom<File>，让 rodio 知道 byte length，后退 seek 才可靠。
    let decoder = match rodio::Decoder::try_from(file) {
        Ok(decoder) => decoder,
        Err(err) => {
            log_engine_failure("重新解码音频失败", &err);
            return Err(TRACK_FILE_UNREADABLE.to_string());
        }
    };
    let (player, mut source) = rodio::Player::new();
    player.set_volume(volume);
    player.append(wrap_decoder(decoder, eq));
    // 先暂停，再在挂到 mixer 之前定位，避免往旧起点漏出几毫秒声音。
    player.pause();
    if position > std::time::Duration::ZERO {
        // 队列里的 current 还是 Empty，直接 seek 会返回 NotSupported；
        // 先拉满一帧把当前音源物化出来，让解码器落在帧边界上。
        let channels = source.channels().get() as usize;
        for _ in 0..channels.max(1) {
            let _ = source.next();
        }
        // 直接 seek 音源：同步执行，不经过 Player::try_seek 的反馈通道，
        // 也不等音频回调。输出设备已经死了也能立即返回。
        if source.try_seek(position).is_err() {
            return Err("音频源不支持后退/跳转".to_string());
        }
    }
    mixer.add(source);
    if !paused {
        player.play();
    }
    Ok(player)
}

/// 处理 cpal 的流错误。
///
/// 缓冲区欠载（ALSA XRUN / EPIPE）是偶发抖动，cpal 自己会 `try_recover` 接着播，
/// 所以只记日志；设备失效（拔耳机、换虚拟声卡）交给播放线程自动重连；
/// 其余后端错误没有可安全重连的路径，按原有行为停机报错。
/// 返回写出的日志事件名，测试据此区分两条日志路径。
fn record_stream_error(err: &rodio::cpal::StreamError, failures: &OutputErrors) -> &'static str {
    let detail = err.to_string();
    let (event, failure) = match err {
        rodio::cpal::StreamError::BufferUnderrun => ("underrun", None),
        rodio::cpal::StreamError::DeviceNotAvailable
        | rodio::cpal::StreamError::StreamInvalidated => {
            ("device_lost", Some(StreamFailure::DeviceLost))
        }
        rodio::cpal::StreamError::BackendSpecific { .. } => {
            ("device_lost", Some(StreamFailure::Fatal))
        }
    };
    log_event(
        LogLevel::Warn,
        LogTopic::Audio,
        event,
        &[("detail", detail.as_str())],
    );
    if let Some(failure) = failure {
        if let Ok(mut slot) = failures.lock() {
            *slot = Some(failure);
        }
    }
    event
}

/// 当前系统的默认输出设备；`None` = 现在没有默认设备。
fn default_output_device() -> Option<rodio::cpal::Device> {
    use rodio::cpal::traits::HostTrait;

    rodio::cpal::default_host().default_output_device()
}

fn open_output(errors: OutputErrors) -> OutputResult {
    use rodio::cpal::traits::DeviceTrait;

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    {
        use crate::audio_config::BackendChoice;
        let use_pipewire = match crate::audio_config::backend() {
            BackendChoice::Alsa => false,
            BackendChoice::PipeWire => true,
            BackendChoice::Auto => !pipewire_output::unavailable(),
        };
        if use_pipewire {
            match pipewire_output::open_output(errors.clone()) {
                Ok(output) => {
                    log_event(
                        LogLevel::Info,
                        LogTopic::Audio,
                        "pipewire_output_opened",
                        &[],
                    );
                    return Ok(output);
                }
                Err(err) => {
                    let detail = err.to_string();
                    log_event(
                        LogLevel::Warn,
                        LogTopic::Audio,
                        "pipewire_output_failed",
                        &[("detail", detail.as_str())],
                    );
                }
            }
        }
    }

    let device = default_output_device().ok_or(rodio::DeviceSinkError::NoDevice)?;
    let selected_device_id = device.id().ok().map(|id| id.to_string());
    let requested_rate = crate::audio_config::sample_rate();
    let sink = rodio::DeviceSinkBuilder::from_device(device)?
        .with_sample_rate(std::num::NonZero::new(requested_rate).unwrap())
        .with_error_callback(move |err| {
            record_stream_error(&err, &errors);
        })
        .open_sink_or_fallback()?;
    let actual_rate = sink.config().sample_rate().get();
    if actual_rate != requested_rate {
        let requested = requested_rate.to_string();
        let actual = actual_rate.to_string();
        log_event(
            LogLevel::Warn,
            LogTopic::Audio,
            "output_rate_fallback",
            &[
                ("requested", requested.as_str()),
                ("actual", actual.as_str()),
            ],
        );
    }
    Ok(AudioOutput::from_sink(sink, selected_device_id))
}

struct OutputWatchdog {
    position: f64,
    advanced_at: std::time::Instant,
}

impl OutputWatchdog {
    fn new(now: std::time::Instant) -> Self {
        Self {
            position: 0.0,
            advanced_at: now,
        }
    }

    fn stalled(&mut self, position: f64, running: bool, now: std::time::Instant) -> bool {
        if !running || (position - self.position).abs() > 0.001 {
            self.position = position;
            self.advanced_at = now;
        }
        running && now.duration_since(self.advanced_at) >= std::time::Duration::from_secs(15)
    }
}

/// 探测系统默认输出设备的稳定 ID（`None` = 现在拿不到默认设备）。
fn probe_default_output_id() -> Option<String> {
    use rodio::cpal::traits::DeviceTrait;

    default_output_device()?.id().ok().map(|id| id.to_string())
}

/// 默认输出设备轮询节流：播放线程 100ms 一个 tick，20 个 tick ≈ 2 秒。
const DEVICE_POLL_TICKS: u8 = 20;

/// 默认输出设备变化检测。
///
/// 初次探测为空（启动时没有设备）不算切换，避免启动瞬间误重建。
/// 探测失败（一瞬间拿不到默认设备）也不算切换，避免把正在播的歌打断。
struct DeviceWatcher {
    last: Option<String>,
    ticks: u8,
}

impl DeviceWatcher {
    fn new(initial: Option<String>) -> Self {
        Self {
            last: initial,
            ticks: 0,
        }
    }

    /// 每个 tick 调用一次；返回候选设备表示默认设备换了，调用方开流成功后再 `reset`。
    ///
    /// 这里**不**直接改基线：开流可能失败（目标设备在枚举瞬间又消失），
    /// 失败时基线必须留在旧设备，下一轮轮询才会再报一次。
    fn poll(&mut self, probe: &mut impl FnMut() -> Option<String>) -> Option<String> {
        self.ticks = self.ticks.saturating_add(1);
        if self.ticks < DEVICE_POLL_TICKS {
            return None;
        }
        self.ticks = 0;
        let current = probe()?;
        match self.last.clone() {
            Some(previous) if previous == current => None,
            Some(_) => Some(current),
            // 还没有基线：只采纳，不算切换（启动时没有设备、重连后探测失败都走这里）。
            None => {
                self.last = Some(current);
                None
            }
        }
    }

    /// 把基线对齐到当前默认设备。
    ///
    /// 自动重连已经处理过这次设备变化：不对齐的话，下一个轮询周期会把它再算成一次
    /// 「切换」并再重建一遍输出（白停一次声音）。
    fn reset(&mut self, current: String) {
        self.last = Some(current);
        self.ticks = 0;
    }

    /// 打开输出后确认轮询基线：优先用实际选中的设备；拿不到就用开流前探到的值。
    fn align_after_open(&mut self, selected: Option<&str>, baseline: Option<String>) {
        match selected.map(str::to_owned).or(baseline) {
            Some(current) => self.reset(current),
            None => self.reset_unknown(),
        }
    }

    /// 丢掉基线：下一次探测只采纳当前设备，不算切换。
    fn reset_unknown(&mut self) {
        self.last = None;
        self.ticks = 0;
    }
}

/// 设备失效后要接回去的播放位置与暂停态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResumePoint {
    position: std::time::Duration,
    paused: bool,
}

/// 设备失效后的自动重连进度。
struct DeviceRecovery {
    /// 下一次尝试要等到这一刻（音频线程 100ms 一个 tick）。
    next_at: std::time::Instant,
    /// 失效那一刻的播放状态。重连期间用户的播放/暂停会改它。
    resume: ResumePoint,
}

impl DeviceRecovery {
    fn start(resume: ResumePoint, now: std::time::Instant, delay: std::time::Duration) -> Self {
        Self {
            next_at: now + delay,
            resume,
        }
    }
}

/// 接上后要稳定播放多久，才算这一轮设备故障结束、重连预算清零。
const RECONNECT_STABLE: std::time::Duration = std::time::Duration::from_secs(10);

/// 重连预算：防止「开一次、响一下、又死」无限重连。
///
/// 每次开输出失败用掉一次；接上后没稳定播放多久又失效，那次「接上」也算一次。
struct ReconnectBudget {
    /// 这一轮已经用掉的次数。
    used: u8,
    /// 最近一次「接上了」的时刻；用来判断下一次失效算不算同一轮故障。
    resumed_at: Option<std::time::Instant>,
}

impl ReconnectBudget {
    fn new() -> Self {
        Self {
            used: 0,
            resumed_at: None,
        }
    }

    /// 设备又失效了：占一个重连名额，返回还能不能自动重连。
    ///
    /// `continuing` = 这次失效发生在重连窗口里（还没接上）。那种情况必须继续累加，
    /// 不能因为 resumed_at 还是 None 就把预算清零——否则后端一直报同一个错时，
    /// 音频线程会按 150ms 无上限地重开输出。
    fn begin_recovery(&mut self, now: std::time::Instant, continuing: bool) -> bool {
        let recent_resume = self
            .resumed_at
            .is_some_and(|at| now.duration_since(at) < RECONNECT_STABLE);
        if continuing || recent_resume {
            self.used = self.used.saturating_add(1);
        } else {
            self.used = 0;
        }
        self.resumed_at = None;
        self.used < RECONNECT_ATTEMPTS
    }

    /// 一次开输出失败：用掉一次预算。
    fn attempt_failed(&mut self) -> bool {
        self.used = self.used.saturating_add(1);
        self.used < RECONNECT_ATTEMPTS
    }

    /// 接上了：开始计时，稳定播放够久就视为新的一轮。
    fn resumed(&mut self, now: std::time::Instant) {
        self.resumed_at = Some(now);
    }

    /// 用户换了曲目 / 停止 / 跳转：这一轮故障到此为止。
    ///
    /// 跳转分支会先用 `seek_keeps_paused` 把重连窗口里的暂停意图取出来再调这里，
    /// 所以预算清零不影响那次暂停被新位置继承。
    fn reset(&mut self) {
        self.used = 0;
        self.resumed_at = None;
    }

    /// 下一次重试要等多久。
    fn next_delay(&self) -> std::time::Duration {
        reconnect_delay(self.used)
    }
}

/// 一次重连尝试的结果。
enum ReconnectStep {
    /// 接上了：输出换了，播放器按原位置重建好；里面是开流前选中的默认设备 id。
    Resumed(Option<String>),
    /// 这次没打开输出：退避后再试。
    Unavailable,
    /// 输出开了但接不回去（文件读不出来等）：重试没用，按这条文案停机。
    Unrecoverable(String),
}

/// 设备失效那一拍的三路决策：能接回去就重连，歌刚好播完就按播完上报，否则报错停机。
///
/// 决策只看有没有可接的位置、是不是刚好播完、预算够不够；
/// 播放器是否存在已经体现在 `resume` 的来源上。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceLossOutcome {
    Recover(ResumePoint),
    Finish,
    Fail,
}

fn device_loss_outcome(
    resume: Option<ResumePoint>,
    ended: bool,
    budget_allows: bool,
) -> DeviceLossOutcome {
    match resume {
        Some(resume) if budget_allows => DeviceLossOutcome::Recover(resume),
        _ if ended => DeviceLossOutcome::Finish,
        _ => DeviceLossOutcome::Fail,
    }
}

/// 重连次数上限：覆盖蓝牙耳机重新握手通常要的那几秒。
const RECONNECT_ATTEMPTS: u8 = 5;

/// 重连节奏：第 1 次失败后等 150ms，之后逐次翻倍（300 / 600 / 1200 / 2400ms）。
///
/// 拔耳机 / 换虚拟声卡后，系统换好默认设备通常要几百毫秒到几秒；固定延时要么白等、
/// 要么在新设备还没就绪时连吃失败，退避两头都能覆盖。
fn reconnect_delay(attempt: u8) -> std::time::Duration {
    std::time::Duration::from_millis(150 * (1u64 << attempt.min(4)))
}

/// 取「接回去」要用的播放位置与暂停态；没有播放器或曲目已经播完时是 `None`。
///
/// 重建/换设备后的播放器要等音频回调拉过第一帧，`get_pos()` 才会从 0 跳到目标；
/// 这之前如果设备又失效，直接用 0 会把歌接回开头。快照里已经写着 seek 目标或
/// 续播位置，拿它兜底。
fn resume_point(
    player: &Option<rodio::Player>,
    state: &Arc<Mutex<PlaybackSnapshot>>,
    latency: std::time::Duration,
) -> Option<ResumePoint> {
    let current = player.as_ref().filter(|current| !current.empty())?;
    let reported = current.get_pos().saturating_sub(latency);
    let position = if reported.is_zero() {
        let fallback = state
            .lock()
            .ok()
            .map(|snap| snap.position_seconds)
            .unwrap_or(0.0);
        if fallback.is_finite() && fallback > 0.0 {
            std::time::Duration::from_secs_f64(fallback)
        } else {
            reported
        }
    } else {
        reported
    };
    Some(ResumePoint {
        position,
        paused: current.is_paused(),
    })
}

/// 停掉并丢掉当前播放器，同时清掉 decoder 采样率回读。
fn stop_player(player: &mut Option<rodio::Player>, eq: &EqControl) {
    if let Some(previous) = player.take() {
        previous.stop();
    }
    eq.clear_decoder_rate();
}

/// 停掉当前播放器并丢掉它的输出。缓存租约与重开路径由调用方决定要不要一起扔
/// （`fail_playback` 扔，自动重连留着——它要拿它们把歌接回原位置）。
fn take_output_and_player(
    player: &mut Option<rodio::Player>,
    output: &mut Option<AudioOutput>,
    eq: &EqControl,
) {
    stop_player(player, eq);
    *output = None;
}

/// 彻底放弃当前曲目：连缓存租约与重开路径一起扔掉。
fn drop_current_output(
    player: &mut Option<rodio::Player>,
    output: &mut Option<AudioOutput>,
    lease: &mut Option<crate::cache::CacheLease>,
    current_path: &mut Option<PathBuf>,
    eq: &EqControl,
) {
    take_output_and_player(player, output, eq);
    *lease = None;
    *current_path = None;
}

/// 放弃当前曲目并报错停机：重连预算用尽、接不回去、或遇到没法重连的流错误。
fn fail_playback(
    player: &mut Option<rodio::Player>,
    output: &mut Option<AudioOutput>,
    lease: &mut Option<crate::cache::CacheLease>,
    current_path: &mut Option<PathBuf>,
    state: &Arc<Mutex<PlaybackSnapshot>>,
    eq: &EqControl,
    message: String,
) {
    drop_current_output(player, output, lease, current_path, eq);
    set_error(state, message);
}

/// 音频线程里重建播放器要改的那组状态，避免每加一个能力就继续拉长参数表。
struct PlaybackContext<'a> {
    output: &'a mut Option<AudioOutput>,
    player: &'a mut Option<rodio::Player>,
    current_path: &'a mut Option<PathBuf>,
    watchdog: &'a mut OutputWatchdog,
    state: &'a Arc<Mutex<PlaybackSnapshot>>,
    stream_error: &'a mut OutputErrors,
    eq: &'a Arc<EqControl>,
}

fn playback_ctx<'a>(
    output: &'a mut Option<AudioOutput>,
    player: &'a mut Option<rodio::Player>,
    current_path: &'a mut Option<PathBuf>,
    watchdog: &'a mut OutputWatchdog,
    state: &'a Arc<Mutex<PlaybackSnapshot>>,
    stream_error: &'a mut OutputErrors,
    eq: &'a Arc<EqControl>,
) -> PlaybackContext<'a> {
    PlaybackContext {
        output,
        player,
        current_path,
        watchdog,
        state,
        stream_error,
        eq,
    }
}

/// 在新输出上按 `resume` 重建播放器并同步快照。
///
/// 调用方负责确认「有位置、有路可重开、输出已打开」；这里只做重建，失败就是失败。
fn attach_player(
    ctx: &mut PlaybackContext<'_>,
    output: &AudioOutput,
    path: &std::path::Path,
    resume: ResumePoint,
    volume: f32,
) -> Result<(), String> {
    let rebuilt = rebuild_player_at(
        output.mixer(),
        path,
        resume.position,
        volume,
        resume.paused,
        ctx.eq,
    )?;
    *ctx.player = Some(rebuilt);
    *ctx.watchdog = OutputWatchdog::new(std::time::Instant::now());
    if let Ok(mut snap) = ctx.state.lock() {
        snap.position_seconds = resume.position.as_secs_f64();
        snap.playing = !resume.paused;
        snap.recovering = false;
        clear_error(&mut snap);
    }
    Ok(())
}

/// 重连窗口里用户的播放/暂停意图：改的是「接回来时要不要出声」。
fn set_recovery_paused(
    recovery: &mut Option<DeviceRecovery>,
    state: &Arc<Mutex<PlaybackSnapshot>>,
    paused: bool,
) {
    let Some(step) = recovery.as_mut() else {
        return;
    };
    if step.resume.paused == paused {
        return;
    }
    step.resume.paused = paused;
    if let Ok(mut snap) = state.lock() {
        snap.playing = !paused;
    }
}

/// seek 重建时要不要出声：重连窗口里按用户最新的暂停意图，否则按播放器现状。
fn seek_keeps_paused(recovery: &Option<DeviceRecovery>, player: &Option<rodio::Player>) -> bool {
    match recovery {
        Some(step) => step.resume.paused,
        None => player.as_ref().is_some_and(rodio::Player::is_paused),
    }
}

/// 自动重连的一次尝试：拿当前默认设备重开输出，再把播放器按失效前的位置接上。
fn try_reconnect(
    ctx: &mut PlaybackContext<'_>,
    recovery: &DeviceRecovery,
    open_output: &mut impl FnMut(OutputErrors) -> OutputResult,
) -> ReconnectStep {
    let Some(path) = (*ctx.current_path).clone() else {
        // 正常情况下有播放器就一定有重开路径；真丢了就没法接回去，别假装成功。
        return ReconnectStep::Unrecoverable("当前曲目没有可重新打开的缓存".to_string());
    };
    let volume = ctx.state.lock().map(|snap| snap.volume).unwrap_or(1.0);
    let opened = match open_output((*ctx.stream_error).clone()) {
        Ok(device) => device,
        Err(err) => {
            log_engine_failure("设备失效后重连音频输出失败", &err);
            return ReconnectStep::Unavailable;
        }
    };
    let selected_device_id = opened.selected_device_id().map(str::to_string);
    let attached = attach_player(ctx, &opened, &path, recovery.resume, volume);
    *ctx.output = Some(opened);
    match attached {
        Ok(()) => ReconnectStep::Resumed(selected_device_id),
        Err(err) => ReconnectStep::Unrecoverable(err),
    }
}

fn audio_thread(
    rx: Receiver<Command>,
    state: Arc<Mutex<PlaybackSnapshot>>,
    eq: Arc<EqControl>,
    mut open_output: impl FnMut(OutputErrors) -> OutputResult,
    mut probe: impl FnMut() -> Option<String>,
) {
    let mut stream_error = Arc::new(Mutex::new(None));
    // 启动打开输出前先记一次默认设备：开流期间设备若又变了，
    // 后面的轮询才看得见这次变化。
    let startup_probe = probe();
    let mut startup_selected = None;
    // 失效的输出会在下一次装载时重新打开，不把启动时/休眠后的失败永久锁死。
    let mut output = match open_output(stream_error.clone()) {
        Ok(device) => {
            startup_selected = device.selected_device_id().map(str::to_owned);
            Some(device)
        }
        Err(err) => {
            log_engine_failure("音频设备不可用", &err);
            set_error_keep_playing(&state, "找不到可用的音频设备。".to_string());
            None
        }
    };

    let mut player: Option<rodio::Player> = None;
    // 重建输出时要从原位置续播，必须记住当前曲目的文件路径。
    let mut current_path: Option<PathBuf> = None;
    let mut device_watcher = DeviceWatcher::new(startup_selected.or(startup_probe));
    let mut current_lease = None;
    let mut watchdog = OutputWatchdog::new(std::time::Instant::now());
    // 当前曲目是否已经上报过「播完」；换曲时重置
    let mut finished_reported = false;
    // 设备失效后的自动重连进度；`None` = 没有在重连。
    let mut recovery: Option<DeviceRecovery> = None;
    // 这一轮设备故障已经用掉的重连预算：接上后稳定播放够久才清零。
    let mut budget = ReconnectBudget::new();
    loop {
        if let Some(failure) = stream_error.lock().ok().and_then(|mut slot| slot.take()) {
            match failure {
                StreamFailure::Fatal => {
                    // 没有可安全重连的路径：与旧行为一致，拆掉输出报错。
                    fail_playback(
                        &mut player,
                        &mut output,
                        &mut current_lease,
                        &mut current_path,
                        &state,
                        eq.as_ref(),
                        AUDIO_OUTPUT_LOST.to_string(),
                    );
                    finished_reported = true;
                    recovery = None;
                }
                StreamFailure::DeviceLost => {
                    // 上一次重连还没接上：位置记在那份进度里；接上了才从播放器现取
                    // （曲目已经播完就没有可接的位置）。
                    let now = std::time::Instant::now();
                    // 还在重连窗口里又报了一次失效：这算同一轮故障，预算要继续累加。
                    let continuing = recovery.is_some();
                    let carried = recovery.take().map(|step| step.resume);
                    // 播放器还在但已经空了：歌是在这一拍自然播完的，
                    // 不是设备把正在响的声音掐断的。
                    let ended = player.as_ref().is_some_and(rodio::Player::empty);
                    let resume = if player.is_some() {
                        resume_point(&player, &state, latency_hint(&output))
                    } else {
                        carried
                    };
                    // 先甩掉失效的输出，但**留着**缓存租约与重开路径：
                    // 自动重连要拿它们把歌接回原位置。
                    take_output_and_player(&mut player, &mut output, eq.as_ref());
                    // 没有在播时不碰预算：那种情况直接落回旧行为。
                    let budget_allows = resume.is_some() && budget.begin_recovery(now, continuing);
                    match device_loss_outcome(resume, ended, budget_allows) {
                        DeviceLossOutcome::Recover(resume) => {
                            recovery =
                                Some(DeviceRecovery::start(resume, now, budget.next_delay()));
                            // 界面继续显示「在播」，但播放记录要把这段没声音的
                            // 窗口排除在收听时长之外。
                            if let Ok(mut snap) = state.lock() {
                                snap.recovering = true;
                            }
                        }
                        DeviceLossOutcome::Finish => {
                            // 曲目刚好在这一拍播完：按正常播完上报，别把一次设备失效
                            // 变成「报错停机」——否则 UI 不会自动切下一首。
                            // 判定走和普通播完同一条规则：跳转在途中先不报，等新位置接上。
                            if report_completion_if_needed(&state, true, finished_reported) {
                                finished_reported = true;
                            }
                        }
                        DeviceLossOutcome::Fail => {
                            // 没有在播（已停止 / 本来就没装载），
                            // 或者这一轮故障的重连预算已经用完：
                            // 与旧行为一致，直接报错等用户重试。
                            fail_playback(
                                &mut player,
                                &mut output,
                                &mut current_lease,
                                &mut current_path,
                                &state,
                                eq.as_ref(),
                                AUDIO_OUTPUT_LOST.to_string(),
                            );
                            finished_reported = true;
                        }
                    }
                }
            }
        }
        if recovery
            .as_ref()
            .is_some_and(|step| std::time::Instant::now() >= step.next_at)
        {
            // 轮询基线要在**打开输出之前**取：开完再探，默认设备若在这中间换了，
            // 基线会记成新设备，而流还绑在旧设备上——之后 poll 看不见变化，
            // 播放就留在已经不是默认的那台设备上。
            let baseline = probe();
            let outcome = {
                let mut ctx = playback_ctx(
                    &mut output,
                    &mut player,
                    &mut current_path,
                    &mut watchdog,
                    &state,
                    &mut stream_error,
                    &eq,
                );
                match &recovery {
                    Some(step) => try_reconnect(&mut ctx, step, &mut open_output),
                    // 上一行刚确认在重连；分支只为不把借用带进可变操作。
                    None => ReconnectStep::Unavailable,
                }
            };
            match outcome {
                ReconnectStep::Resumed(selected_device_id) => {
                    recovery = None;
                    finished_reported = false;
                    // 接上了先记时间：稳定播放够久预算才清零。
                    budget.resumed(std::time::Instant::now());
                    // 这次设备变化已经由重连处理过：把轮询基线对齐到**开流前选中的
                    // 默认设备**，免得 2 秒后又把它算成一次「切换」再重建一遍；
                    // 如果默认设备之后又换到别的设备，轮询仍能看见。
                    // 选中 id 拿不到（测试的 detached 输出）就退回开流前的探测结果；
                    // 两边都没有才置空，下一次探测只采纳。
                    device_watcher.align_after_open(selected_device_id.as_deref(), baseline);
                }
                ReconnectStep::Unavailable => {
                    if budget.attempt_failed() {
                        if let Some(step) = recovery.as_mut() {
                            step.next_at = std::time::Instant::now() + budget.next_delay();
                        }
                    } else {
                        fail_playback(
                            &mut player,
                            &mut output,
                            &mut current_lease,
                            &mut current_path,
                            &state,
                            eq.as_ref(),
                            AUDIO_OUTPUT_LOST.to_string(),
                        );
                        finished_reported = true;
                        recovery = None;
                    }
                }
                ReconnectStep::Unrecoverable(message) => {
                    fail_playback(
                        &mut player,
                        &mut output,
                        &mut current_lease,
                        &mut current_path,
                        &state,
                        eq.as_ref(),
                        message,
                    );
                    finished_reported = true;
                    recovery = None;
                }
            }
        }
        // 为什么要超时 recv：进度必须**持续**更新（UI 的进度条依赖它）。
        // 之前只在 play/pause 时同步一次，所以进度条永远停在 0。
        let command = match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(command) => Some(command),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Some(command) = command else {
            if let Some(current) = &player {
                if watchdog.stalled(
                    current.get_pos().as_secs_f64(),
                    !current.is_paused() && !current.empty(),
                    std::time::Instant::now(),
                ) {
                    fail_playback(
                        &mut player,
                        &mut output,
                        &mut current_lease,
                        &mut current_path,
                        &state,
                        eq.as_ref(),
                        "音频输出长时间无响应，请重试播放".to_string(),
                    );
                    finished_reported = true;
                    continue;
                }
                sync_progress(&state, current, latency_hint(&output));
                // 播完：置 finished，UI 会据此自动切下一首
                // 注意：sync_progress 会把 playing 置 false，所以这里不能用 playing 判断，
                // 必须用本地的 finished_reported 标志（否则自动下一首永远不触发）。
                if report_completion_if_needed(&state, current.empty(), finished_reported) {
                    finished_reported = true;
                    eq.clear_decoder_rate();
                }
            }
            // 设备切换放在「播完」判定**之后**：如果恰好在这个 tick 播完，
            // 必须先上报 finished（UI 才会切下一首），否则重建输出会把空播放器
            // 丢掉，finished 永远不触发，播放会卡在上一首的结尾。
            // 系统默认输出设备被切换（Windows 音响 → USB 耳机、macOS 换 AirPods…）：
            // 已打开的流仍绑在旧设备上，不重建就得重启应用才生效。
            if output.is_some() {
                if let Some(candidate) = device_watcher.poll(&mut probe) {
                    let switched = {
                        let mut ctx = playback_ctx(
                            &mut output,
                            &mut player,
                            &mut current_path,
                            &mut watchdog,
                            &state,
                            &mut stream_error,
                            &eq,
                        );
                        follow_default_output(&mut ctx, &mut open_output)
                    };
                    if switched {
                        device_watcher.reset(candidate);
                    }
                }
            }
            continue;
        };
        match command {
            Command::Load {
                track,
                path,
                quality,
                quality_rank,
                preview,
                lease,
                sequence,
            } => {
                stop_player(&mut player, eq.as_ref());
                current_lease = None;
                // 换了曲目就先断掉旧路径：装载失败时播放器已经没了，
                // 但这条路径还指着上一首，拖进度条会拿它重建播放器。
                current_path = None;
                // 新装载优先：还没接上的自动重连属于上一首，直接作废。
                recovery = None;
                budget.reset();
                if output.is_none() {
                    match open_output(stream_error.clone()) {
                        Ok(device) => output = Some(device),
                        Err(err) => {
                            log_engine_failure("装载时重开音频设备失败", &err);
                            load_failed(
                                &state,
                                &track,
                                sequence,
                                "找不到可用的音频设备。".to_string(),
                            );
                            continue;
                        }
                    }
                }
                let Some(device) = &output else {
                    continue;
                };
                let file = match std::fs::File::open(&path) {
                    Ok(file) => file,
                    Err(err) => {
                        log_engine_failure("打开音频文件失败", &err);
                        let message = TRACK_FILE_UNREADABLE.to_string();
                        load_failed(&state, &track, sequence, message);
                        continue;
                    }
                };
                let decoder = match rodio::Decoder::try_from(file) {
                    Ok(decoder) => decoder,
                    Err(err) => {
                        // 无效缓存不能永久冒充命中；下一次播放重新下载，而不是反复读坏文件。
                        log_engine_failure("解码失败（文件可能未解密）", &err);
                        crate::cache::invalidate_audio(&path);
                        let message = TRACK_FILE_UNREADABLE.to_string();
                        load_failed(&state, &track, sequence, message);
                        continue;
                    }
                };
                let (new_player, source) = rodio::Player::new();
                let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                new_player.set_volume(volume);
                new_player.append(wrap_decoder(decoder, &eq));
                device.mixer().add(source);
                new_player.play();
                if let Ok(mut snap) = state.lock() {
                    snap.load_seq = sequence;
                    snap.track_id = track.id.clone();
                    snap.title = track.title.clone();
                    snap.playing = true;
                    snap.position_seconds = 0.0;
                    snap.duration_seconds = track.duration_seconds.max(0) as f64;
                    snap.quality = quality.clone();
                    snap.quality_rank = quality_rank;
                    snap.preview = preview;
                    snap.recovering = false;
                    clear_error(&mut snap);
                    snap.finished = false;
                    snap.seek_pending = false;
                    finished_reported = false;
                }
                player = Some(new_player);
                current_path = Some(path);
                watchdog = OutputWatchdog::new(std::time::Instant::now());
                current_lease = Some(lease);
            }
            Command::Toggle => {
                if let Some(current) = &player {
                    if current.is_paused() {
                        current.play();
                    } else {
                        current.pause();
                    }
                    sync_progress(&state, current, latency_hint(&output));
                } else if recovery.is_some() {
                    // 重连窗口里按当前意图取反：本来在播就改成暂停，反之亦然。
                    let pause = state.lock().map(|snap| snap.playing).unwrap_or(false);
                    set_recovery_paused(&mut recovery, &state, pause);
                } else {
                    set_error(&state, "还没有可播放的曲目".to_string());
                }
            }
            Command::Play => {
                if let Some(current) = &player {
                    current.play();
                    sync_progress(&state, current, latency_hint(&output));
                } else {
                    set_recovery_paused(&mut recovery, &state, false);
                }
            }
            Command::Pause => {
                if let Some(current) = &player {
                    current.pause();
                    sync_progress(&state, current, latency_hint(&output));
                } else {
                    set_recovery_paused(&mut recovery, &state, true);
                }
            }
            Command::Stop { forget } => {
                stop_player(&mut player, eq.as_ref());
                current_lease = None;
                current_path = None;
                recovery = None;
                budget.reset();
                if let Ok(mut snap) = state.lock() {
                    if forget {
                        // 连曲目身份一起清：排在 Stop 之前的 Load 可能刚把旧曲目
                        // 写回快照，这里在音频线程同一把锁里统一收掉。
                        clear_playback_state(&mut snap);
                        snap.forget_seq = snap.forget_seq.wrapping_add(1);
                    } else {
                        stop_playback_state(&mut snap);
                    }
                }
            }
            Command::Seek {
                seconds,
                track_id,
                load_seq,
            } => {
                // 命令排队期间即使同曲重新装载，也不能跳到上次播放的位置。
                if !state
                    .lock()
                    .is_ok_and(|snap| snap.track_id == track_id && snap.load_seq == load_seq)
                {
                    continue;
                }

                let target = std::time::Duration::from_secs_f64(seconds);
                let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                // 用户主动拖进度条优先于自动重连：这一跳之后按新位置重开，
                // 但重连窗口里按下的暂停态要继承下来，不能一拖进度就自己出声。
                let paused = seek_keeps_paused(&recovery, &player);
                recovery = None;
                budget.reset();
                stop_player(&mut player, eq.as_ref());
                if output.is_none() {
                    match open_output(stream_error.clone()) {
                        Ok(device) => output = Some(device),
                        Err(err) => {
                            finished_reported = true;
                            log_engine_failure("重开音频输出失败", &err);
                            let message = AUDIO_DEVICE_UNAVAILABLE.to_string();
                            mark_seek_failed(&state, message);
                            continue;
                        }
                    }
                }
                let Some(path) = current_path.clone() else {
                    finished_reported = true;
                    mark_seek_failed(&state, "当前曲目没有可重新打开的缓存".to_string());
                    continue;
                };
                let Some(device) = output.as_ref() else {
                    finished_reported = true;
                    let message = AUDIO_DEVICE_UNAVAILABLE.to_string();
                    mark_seek_failed(&state, message);
                    continue;
                };
                match rebuild_player_at(device.mixer(), &path, target, volume, paused, &eq) {
                    Ok(rebuilt) => {
                        player = Some(rebuilt);
                        watchdog = OutputWatchdog::new(std::time::Instant::now());
                        mark_seek_succeeded(&state, seconds, !paused);
                        finished_reported = false;
                    }
                    Err(err) => {
                        // 绝不能把空 player 留在“尚未上报完成”的状态：
                        // 下一个 tick 会重新上报 finished，UI 仍会自动下一首。
                        finished_reported = true;
                        mark_seek_failed(&state, err);
                    }
                }
            }
            Command::SetVolume(volume) => {
                if let Some(current) = &player {
                    current.set_volume(volume);
                }
                if let Ok(mut snap) = state.lock() {
                    snap.volume = volume;
                }
            }
            Command::ReconfigureAudio => {
                let was_reported = finished_reported;
                finished_reported =
                    report_completion_before_reconfigure(&player, &state, finished_reported);
                if !was_reported && finished_reported {
                    eq.clear_decoder_rate();
                }
                // 设备失效后正在自动重连：此时还没有输出，别再额外开一次流。
                // 把重连提前到下一 tick，直接用新配置开流并按原续播点接回，
                // 避免双开流、回退到失效前的旧位置，或误报「已保留当前输出」。
                if let Some(step) = recovery.as_mut() {
                    step.next_at = std::time::Instant::now();
                    continue;
                }
                if output.is_none() {
                    // 基线要在打开输出前取：开流期间默认设备若又变了，
                    // 开完再探会把基线记成新设备，之后 poll 就看不见这次切换。
                    let baseline = probe();
                    match open_output(stream_error.clone()) {
                        Ok(device) => {
                            device_watcher.align_after_open(device.selected_device_id(), baseline);
                            output = Some(device);
                            clear_nonfatal_error(&state);
                        }
                        Err(err) => {
                            log_engine_failure("重配音频输出失败", &err);
                            set_error_keep_playing(&state, "找不到可用的音频设备。".to_string());
                        }
                    }
                } else {
                    let baseline = probe();
                    let switched = {
                        let mut ctx = playback_ctx(
                            &mut output,
                            &mut player,
                            &mut current_path,
                            &mut watchdog,
                            &state,
                            &mut stream_error,
                            &eq,
                        );
                        follow_default_output(&mut ctx, &mut open_output)
                    };
                    if switched {
                        if let Some(device) = output.as_ref() {
                            device_watcher.align_after_open(device.selected_device_id(), baseline);
                        }
                    } else {
                        set_error_keep_playing(
                            &state,
                            "音频输出重配失败，已保留当前输出。".to_string(),
                        );
                    }
                }
            }
        }
        if let Some(current) = &player {
            sync_progress(&state, current, latency_hint(&output));
        }
    }
}

fn latency_hint(output: &Option<AudioOutput>) -> std::time::Duration {
    output
        .as_ref()
        .map_or(std::time::Duration::ZERO, AudioOutput::latency)
}

/// 默认设备变化后把输出重建到新设备，并从原位置继续播放。
///
/// 打开新设备失败时**保留旧流**（例如目标设备刚好在枚举瞬间消失），
/// 下一次轮询再试，避免一次瞬时失败把正在播的歌停掉。
///
/// 返回 `true` = 这次候选已经处理完，调用方可以提交轮询基线：包括输出切过去了、
/// 但接不回播放器并已报错的路径；返回 `false` = 新输出没打开，旧流保留，
/// 下一轮轮询会再报同一个候选。
fn follow_default_output(
    ctx: &mut PlaybackContext<'_>,
    open_output: &mut impl FnMut(OutputErrors) -> OutputResult,
) -> bool {
    let volume = ctx.state.lock().map(|snap| snap.volume).unwrap_or(1.0);

    // 切换期间旧流仍然活着：给它单独的错误槽，避免旧流在等待新流就绪时
    // 写入的错误被 worker 误判成新流失效。新流接管后才替换全局错误槽。
    let candidate_errors: OutputErrors = Arc::new(Mutex::new(None));
    let new_output = match open_output(candidate_errors.clone()) {
        Ok(output) => output,
        Err(err) => {
            // 打开失败：基线不动，下一轮轮询会再报同一个候选，不会把这次切换吞掉。
            // 也记一笔日志，免得一台一直打不开的设备在每 2 秒的重试里完全静默。
            log_engine_failure("切换音频设备后打开输出失败", &err);
            return false;
        }
    };
    // 候选输出打开可能等待 PipeWire 初始化；这期间旧流仍在播放，
    // 所以必须在打开成功后再取续播位置，避免把等待期已播过的音频重播一遍。
    let resume = resume_point(&*ctx.player, ctx.state, latency_hint(&*ctx.output));
    stop_player(ctx.player, ctx.eq.as_ref());
    // 旧播放器和旧输出都停掉后，才让新流的错误槽成为后续唯一的错误来源。
    *ctx.output = None;
    *ctx.stream_error = candidate_errors;
    let Some(resume) = resume else {
        // 没在播（已停止 / 已播完）：换好输出即可，下一次装载直接用新设备。
        // 但同拍排着 pending Seek 时要留住路径，否则下一条 Seek 找不到缓存重建。
        let seek_pending = ctx
            .state
            .lock()
            .map(|snap| snap.seek_pending)
            .unwrap_or(false);
        if !seek_pending {
            *ctx.current_path = None;
        }
        *ctx.output = Some(new_output);
        clear_nonfatal_error(ctx.state);
        return true;
    };
    let Some(path) = ctx.current_path.take() else {
        // 有位置却没路可重开：别让界面以为还在播，报一句实话。
        *ctx.output = Some(new_output);
        set_error(ctx.state, "切换音频设备后没能继续播放。".to_string());
        return true;
    };
    let attached = attach_player(ctx, &new_output, &path, resume, volume);
    *ctx.output = Some(new_output);
    if let Err(err) = attached {
        // 重建失败：这条路径在新设备上也没用了（`take` 之后不塞回去），
        // 别让下次拖进度条再失败一次。播放器已经停了，再开一次输出也接不回来，
        // 所以这次候选算处理完，别让轮询每 2 秒白开一次流。
        log_engine_failure("切换音频设备后重新打开失败", &err);
        set_error(ctx.state, "切换音频设备后没能继续播放。".to_string());
        return true;
    }
    *ctx.current_path = Some(path);
    true
}

/// 秒 → `mm:ss`。
fn format_seconds(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// 音频缓存目录。
pub fn cache_dir() -> std::path::PathBuf {
    crate::cache::root_dir().join("audio")
}

/// 封面缓存目录。
pub fn cover_cache_dir() -> std::path::PathBuf {
    crate::cache::root_dir().join("covers")
}

/// 缓存统计：音频、封面两棵树的用量（字节、文件数、歌曲数，以及读全了没有）。
///
/// * 字节数含**全部**文件（`.m4a` / `.quality` 边车 / 下载中的 `.part` /
///   封面原图子目录）；
/// * 「歌曲数」只数顶层 `.m4a`：边车和临时文件不是歌，全算会把数量翻倍（踩过）；
/// * 「封面张数」数封面树里的全部文件（缩略图、原图、写了一半的临时文件都算）。
///
/// 与维护共用 [`crate::cache::CacheUsage::scan`]：同一份遍历口径（不跟随符号链接、
/// 不重复两套实现），读不到的部分同样不计入，但会把「没读全」带出来，
/// 设置页据此把数字标成「至少」。
///
/// 注意：这是同步扫盘，别在渲染路径里每帧调 —— 调用方应后台执行并缓存结果。
pub fn cache_stats() -> crate::cache::CacheUsageSummary {
    crate::cache::CacheUsageSummary {
        audio: crate::cache::CacheUsage::scan(&cache_dir()),
        covers: crate::cache::CacheUsage::scan(&cover_cache_dir()),
    }
}

/// 清空缓存（音频 + 封面 + 贡献者图 + 听歌模式快照），返回删除的文件数与这轮读没读全。
///
/// 贡献者图是缓存根下的单个文件，单独删，删掉了才计数，删不掉不改「没读全」的提示。
///
/// audio、covers 走 [`crate::cache::clear_subdir`]：越界、软链、不是目录这几类目标记进
/// `refused`；目录打得开但有条目读不到，记的是 `incomplete`，界面上是另一套提示。
/// 听歌模式快照走 [`crate::scene_cache::remove_all_scene_modes`]，先加清理代数再进写锁，
/// 顺手挡住还在排队的写盘。
pub fn clear_cache() -> crate::cache::ClearReport {
    let audio = crate::cache::clear_subdir(&cache_dir());
    let covers = crate::cache::clear_subdir(&cover_cache_dir());
    let contributors = usize::from(crate::contributors::remove_contributors_svg());
    let scene_modes = crate::scene_cache::remove_all_scene_modes();
    crate::cache::ClearReport {
        removed: audio.removed + covers.removed + contributors + scene_modes.removed,
        incomplete: audio.incomplete || covers.incomplete || scene_modes.incomplete,
        refused: audio.refused + covers.refused + scene_modes.refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{rms, SpanSource};

    #[test]
    #[ignore = "requires a system audio device"]
    fn system_output_opens_with_configured_rate() {
        let _lock = crate::env_test_lock();
        let _backend = crate::EnvGuard::set("SODAM_AUDIO_BACKEND", std::ffi::OsStr::new("alsa"));
        let _rate = crate::EnvGuard::set("SODAM_AUDIO_RATE", std::ffi::OsStr::new("96000"));
        let output = open_output(Arc::new(Mutex::new(None))).expect("system output should open");
        match output._sink {
            Some(OutputSink::Rodio(sink)) => {
                // 真机用例必须验证配置真正生效；设备不支持时应能看出回退。
                assert_eq!(sink.config().sample_rate().get(), 96_000);
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Some(OutputSink::PipeWire(_)) => panic!("forced ALSA should not select PipeWire"),
            None => panic!("system output should keep a sink alive"),
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "requires a running PipeWire session"]
    fn pipewire_output_opens_with_live_session() {
        let errors = Arc::new(Mutex::new(None));
        let output =
            pipewire_output::open_output(errors).expect("PipeWire session should accept a stream");
        assert!(matches!(output._sink, Some(OutputSink::PipeWire(_))));
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "requires a running PipeWire session"]
    fn pipewire_plays_generated_wav() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(5)).unwrap();

        let native_errors = Arc::new(Mutex::new(None));
        let used_native = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let used_in_open = used_native.clone();
        let engine = PlaybackEngine::with_output(
            1.0,
            move |errors| {
                let _ = errors;
                let output = pipewire_output::open_output(native_errors.clone())
                    .map_err(|_| rodio::DeviceSinkError::NoDevice)?;
                used_in_open.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(output)
            },
            || None,
        );
        let seq = engine.load(
            TrackItem {
                id: "pw-live".into(),
                duration_seconds: 5,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == seq);
        assert!(
            snap.error.is_empty(),
            "原生 PipeWire 装载失败：{}",
            snap.error
        );
        assert!(snap.playing);
        let progressed = wait_for(&engine, |snap| snap.position_seconds > 0.0);
        assert!(
            used_native.load(std::sync::atomic::Ordering::SeqCst),
            "测试不能通过 ALSA fallback 假通过"
        );
        assert!(progressed.position_seconds > 0.0);
    }

    #[test]
    fn output_switch_discards_errors_from_the_retired_stream() {
        let mut stream_error: OutputErrors = Arc::new(Mutex::new(None));
        let retired_errors = stream_error.clone();
        let mut open = move |_errors: OutputErrors| {
            // 旧流在等待新流就绪期间报告失效。
            *retired_errors.lock().unwrap() = Some(StreamFailure::DeviceLost);
            Ok(fake_output_with_id(Some("new")))
        };
        let mut output = Some(fake_output_with_id(Some("old")));
        let mut player = None;
        let mut current_path = None;
        let mut watchdog = OutputWatchdog::new(std::time::Instant::now());
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        let eq = test_eq_control();
        let mut ctx = PlaybackContext {
            output: &mut output,
            player: &mut player,
            current_path: &mut current_path,
            watchdog: &mut watchdog,
            state: &state,
            stream_error: &mut stream_error,
            eq: &eq,
        };

        assert!(follow_default_output(&mut ctx, &mut open));
        assert!(stream_error.lock().unwrap().is_none());
        assert_eq!(
            output
                .as_ref()
                .and_then(|output| output.selected_device_id()),
            Some("new")
        );
    }

    /// ReconfigureAudio 与 pending Seek 同拍、player 已空时：必须留住当前曲目路径，
    /// 否则下一条 Seek 因找不到缓存而报「当前曲目没有可重新打开的缓存」。
    #[test]
    fn output_switch_keeps_current_path_when_seek_pending() {
        let mut stream_error: OutputErrors = Arc::new(Mutex::new(None));
        let mut open = move |_errors: OutputErrors| Ok(fake_output_with_id(Some("new")));
        let mut output = Some(fake_output_with_id(Some("old")));
        let mut player = None;
        let mut current_path = Some(PathBuf::from("song.m4a"));
        let mut watchdog = OutputWatchdog::new(std::time::Instant::now());
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            seek_pending: true,
            ..Default::default()
        }));
        let eq = test_eq_control();
        let mut ctx = PlaybackContext {
            output: &mut output,
            player: &mut player,
            current_path: &mut current_path,
            watchdog: &mut watchdog,
            state: &state,
            stream_error: &mut stream_error,
            eq: &eq,
        };

        assert!(follow_default_output(&mut ctx, &mut open));
        assert_eq!(
            output
                .as_ref()
                .and_then(|output| output.selected_device_id()),
            Some("new")
        );
        assert_eq!(
            current_path,
            Some(PathBuf::from("song.m4a")),
            "pending Seek 时不能清掉当前曲目路径"
        );
    }

    /// 没有 pending Seek 时，空播放器的输出切换仍按原语义清掉路径。
    #[test]
    fn output_switch_clears_current_path_without_pending_seek() {
        let mut stream_error: OutputErrors = Arc::new(Mutex::new(None));
        let mut open = move |_errors: OutputErrors| Ok(fake_output_with_id(Some("new")));
        let mut output = Some(fake_output_with_id(Some("old")));
        let mut player = None;
        let mut current_path = Some(PathBuf::from("song.m4a"));
        let mut watchdog = OutputWatchdog::new(std::time::Instant::now());
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        let eq = test_eq_control();
        let mut ctx = PlaybackContext {
            output: &mut output,
            player: &mut player,
            current_path: &mut current_path,
            watchdog: &mut watchdog,
            state: &state,
            stream_error: &mut stream_error,
            eq: &eq,
        };

        assert!(follow_default_output(&mut ctx, &mut open));
        assert_eq!(current_path, None, "无 pending Seek 时按原语义清空路径");
    }

    #[test]
    fn reconfigure_reports_completion_for_empty_player() {
        let (player, _source) = rodio::Player::new();
        assert!(player.empty());
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));

        assert!(report_completion_before_reconfigure(
            &Some(player),
            &state,
            false
        ));
        let snap = state.lock().unwrap();
        assert!(snap.finished);
        assert_eq!(snap.finished_seq, 1);
    }

    #[test]
    fn reconfigure_failure_preserves_playback_state() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            playing: true,
            finished: false,
            recovering: true,
            ..Default::default()
        }));

        set_error_keep_playing(&state, "音频输出重配失败，已保留当前输出。".to_string());
        let snap = state.lock().unwrap();
        assert!(snap.playing);
        assert!(!snap.finished);
        assert!(snap.recovering);
        assert!(!snap.error.is_empty());
        assert!(snap.error_keep_playing);
        assert_eq!(snap.error_seq, 1);
    }

    #[test]
    fn clear_nonfatal_error_keeps_fatal_errors() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        set_error_keep_playing(&state, "音频输出重配失败，已保留当前输出。".to_string());
        clear_nonfatal_error(&state);
        let snap = state.lock().unwrap();
        assert!(snap.error.is_empty());
        assert!(!snap.error_keep_playing);
        assert_eq!(snap.error_seq, 2);
        drop(snap);

        set_error(&state, "解码失败".to_string());
        clear_nonfatal_error(&state);
        let snap = state.lock().unwrap();
        assert_eq!(snap.error, "解码失败");
        assert!(!snap.error_keep_playing);
    }

    #[test]
    fn clear_error_advances_sequence_for_ui() {
        let mut snap = PlaybackSnapshot {
            error: "音频输出重配失败，已保留当前输出。".to_string(),
            error_seq: 7,
            ..Default::default()
        };
        clear_error(&mut snap);
        assert!(snap.error.is_empty());
        assert_eq!(snap.error_seq, 8, "清掉错误也要让 UI 心跳发现变化");
        clear_error(&mut snap);
        assert_eq!(snap.error_seq, 8, "已经干净时不要空涨序号");
    }

    #[test]
    fn reconfigure_without_output_reports_missing_device() {
        let engine =
            PlaybackEngine::with_output(0.0, |_| Err(rodio::DeviceSinkError::NoDevice), || None);
        let initial = wait_for(&engine, |snap| !snap.error.is_empty());
        assert!(!initial.error.is_empty(), "初始无设备应写入错误");

        let current = engine.snapshot().volume;
        let mut ack = 0.42;
        while (ack - current).abs() < 0.001 {
            ack += 0.01;
        }
        engine.reconfigure_audio();
        engine.set_volume(ack);
        let snap = wait_for(&engine, |snap| (snap.volume - ack).abs() < 0.001);
        assert!((snap.volume - ack).abs() < 0.001, "重配命令没有处理完");
        assert_eq!(
            snap.error, "找不到可用的音频设备。",
            "没有旧输出时不能谎称已保留当前输出"
        );
        assert!(snap.error_keep_playing);
    }

    #[test]
    fn reconfigure_poll_uses_pre_open_device_baseline() {
        let probe = Arc::new(Mutex::new(Some("old".to_string())));
        let probe_for_open = probe.clone();
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_opens = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |_| {
                let attempt = worker_opens.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    return Err(rodio::DeviceSinkError::NoDevice);
                }
                // 开流过程中默认设备变化：基线必须保留开流前的 old，
                // 下一个轮询周期才能发现 new 并重建。
                *probe_for_open.lock().unwrap() = Some("new".to_string());
                // 选中设备 ID 为空（原生 PipeWire 就是这样）：验证退回开流前基线。
                Ok(fake_output_with_id(None))
            },
            move || probe.lock().unwrap().clone(),
        );
        let snap = wait_for(&engine, |snap| !snap.error.is_empty());
        assert!(!snap.error.is_empty(), "初始无设备应写入错误");

        engine.reconfigure_audio();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while opens.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            opens.load(Ordering::SeqCst),
            2,
            "重配后累计应打开两次（启动失败一次 + 重配成功一次）"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while opens.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            opens.load(Ordering::SeqCst),
            3,
            "打开期间默认设备变化后，poll 应仍能发现并重建"
        );
    }

    #[test]
    fn reconfigure_audio_reopens_output_and_keeps_playing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(5)).unwrap();
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_opens = opens.clone();
        let engine = PlaybackEngine::with_output(
            1.0,
            move |_| {
                worker_opens.fetch_add(1, Ordering::SeqCst);
                Ok(fake_output())
            },
            || None,
        );
        let seq = engine.load(
            TrackItem {
                id: "reconfigure".into(),
                duration_seconds: 5,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == seq);
        assert!(snap.playing, "装载后应继续播放");

        engine.reconfigure_audio();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while opens.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 2, "设置变化必须重开输出");
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.0);
        assert!(snap.position_seconds > 0.0, "重开输出后进度没有前进");
        assert!(snap.playing && snap.error.is_empty());
    }

    /// 设备失效后处于自动重连窗口时改音频设置：重配不能抢先多开一次流，
    /// 下一次重连仍要按 recovery.resume 的位置与暂停态接回。
    #[test]
    fn reconfigure_during_recovery_does_not_open_a_second_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let successful_opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let allow_resume = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recorded = slots.clone();
        let counted = calls.clone();
        let opened = successful_opens.clone();
        let resume_ready = allow_resume.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                // 启动成功；第一次重连失败把窗口撑开，之后的退避重试
                // 等测试确认重配没有抢先开流再放行。
                if attempt == 0 || (attempt >= 2 && resume_ready.load(Ordering::SeqCst)) {
                    opened.fetch_add(1, Ordering::SeqCst);
                    Ok(fake_output())
                } else {
                    Err(rodio::DeviceSinkError::NoDevice)
                }
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.1);
        assert!(snap.position_seconds > 0.1, "等待进度增长超时");
        engine.pause();
        let snap = wait_for(&engine, |snap| !snap.playing);
        let before = snap.position_seconds;

        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        // 等第一次重连尝试失败：此时确实处于 recovery 窗口里。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline
            && (calls.load(Ordering::SeqCst) < 2 || !engine.snapshot().recovering)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            calls.load(Ordering::SeqCst) >= 2 && engine.snapshot().recovering,
            "重连没有真的发生，用例没咬住窗口"
        );

        let calls_before = calls.load(Ordering::SeqCst);
        engine.reconfigure_audio();
        // 音量回执排在重配命令之后，等它回来才证明重配已被处理。
        let current = engine.snapshot().volume;
        let mut ack = 0.42;
        while (ack - current).abs() < 0.001 {
            ack += 0.01;
        }
        engine.set_volume(ack);
        let snap = wait_for(&engine, |snap| (snap.volume - ack).abs() < 0.001);
        assert!(
            (snap.volume - ack).abs() < 0.001,
            "音量回执没有回来，说明重配命令没被处理"
        );
        assert!(
            snap.error.is_empty(),
            "重连窗口里的重配不该报错：{}",
            snap.error
        );
        assert!(snap.recovering, "重配不该提前结束重连窗口");
        assert_eq!(
            successful_opens.load(Ordering::SeqCst),
            1,
            "重配不能抢先开出第二个输出"
        );
        assert!(
            calls.load(Ordering::SeqCst) - calls_before <= 1,
            "重配不能立即多开一次流（至多只有一次退避重试）"
        );

        // 放行退避重试：依然要走原来的 recovery.resume，按暂停态与旧位置接回。
        allow_resume.store(true, Ordering::SeqCst);
        let snap = wait_for(&engine, |snap| !snap.recovering && snap.error.is_empty());
        assert!(!snap.recovering, "放行后应接回并结束重连窗口");
        assert!(snap.error.is_empty(), "接回不该报错：{}", snap.error);
        assert!(!snap.playing, "recovery.resume 的暂停态要保留");
        assert!(
            (snap.position_seconds - before).abs() < 0.5,
            "续播位置要沿用 recovery.resume：before={before}, after={}",
            snap.position_seconds
        );
        assert_eq!(
            successful_opens.load(Ordering::SeqCst),
            2,
            "只允许启动 + 一次重连成功，重配不得额外开流"
        );
    }

    #[test]
    fn output_switch_captures_resume_after_candidate_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, source) = rodio::mixer::mixer(channels, rate);
        let _source = source;
        let mut output = Some(AudioOutput::detached_with_id(mixer, Some("old".into())));
        let mut player = Some(
            rebuild_player_at(
                output.as_ref().unwrap().mixer(),
                &path,
                std::time::Duration::ZERO,
                1.0,
                false,
                &test_eq_control(),
            )
            .unwrap(),
        );
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        let state_for_open = state.clone();
        let mut open = move |_errors: OutputErrors| {
            // 候选输出初始化期间旧流继续播放；快照位置随之前进。
            state_for_open.lock().unwrap().position_seconds = 2.0;
            Ok(fake_output_with_id(Some("new")))
        };
        let mut current_path = Some(path);
        let mut watchdog = OutputWatchdog::new(std::time::Instant::now());
        let mut stream_error: OutputErrors = Arc::new(Mutex::new(None));
        let eq = test_eq_control();
        let mut ctx = PlaybackContext {
            output: &mut output,
            player: &mut player,
            current_path: &mut current_path,
            watchdog: &mut watchdog,
            state: &state,
            stream_error: &mut stream_error,
            eq: &eq,
        };

        assert!(follow_default_output(&mut ctx, &mut open));
        assert!(
            (state.lock().unwrap().position_seconds - 2.0).abs() < 0.01,
            "resume 应在候选输出打开后取，而不是打开前"
        );
    }

    /// 「清空缓存」连贡献者图一起删、删除数算一份；图不在时不再计数，
    /// 也不影响 incomplete 口径（#342）。
    #[test]
    fn clear_cache_counts_the_contributors_image_once() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        // root_dir() 每次调用都读环境变量，整轮清空都落在临时目录里。
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        let audio = dir.path().join("audio");
        let covers = dir.path().join("covers");
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::create_dir_all(&covers).unwrap();
        std::fs::write(audio.join("song.m4a"), b"audio").unwrap();
        std::fs::write(covers.join("cover.img"), b"cover").unwrap();
        let image = dir.path().join("contributors.svg");
        std::fs::write(&image, b"<svg></svg>").unwrap();

        let report = clear_cache();
        assert_eq!(report.removed, 3);
        assert!(!report.incomplete);
        assert_eq!(report.refused, 0, "两个目录都在，不该有被拒的");
        assert!(!image.exists());

        // 图已经不在：这一轮不再计数，也算删干净。
        let report = clear_cache();
        assert_eq!(report.removed, 0);
        assert!(!report.incomplete);
    }

    /// 「清空缓存」把听歌模式快照一起删掉，按实际删掉的文件计数（#394）。
    #[test]
    fn clear_cache_also_drops_the_scene_modes_snapshots() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        let scenes = dir.path().join("scenes");
        std::fs::create_dir_all(&scenes).unwrap();
        std::fs::write(scenes.join("a.json"), b"{}").unwrap();
        std::fs::write(scenes.join("b.json"), b"{}").unwrap();

        let report = clear_cache();
        assert_eq!(report.removed, 2, "两份快照都要算进删除数");
        assert!(!report.incomplete);
        assert!(!scenes.exists(), "目录里的东西删完，空目录也收掉");
    }

    /// 图删不掉（位置上是个目录，remove_file 必然失败）时：不计入 removed，
    /// 也不把 incomplete 弄成 true——删失败不改「读全了」的口径（#342）。
    #[test]
    fn clear_cache_keeps_the_count_when_the_image_cannot_be_deleted() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        let audio = dir.path().join("audio");
        let covers = dir.path().join("covers");
        std::fs::create_dir_all(&audio).unwrap();
        std::fs::create_dir_all(&covers).unwrap();
        std::fs::write(audio.join("song.m4a"), b"audio").unwrap();
        std::fs::write(covers.join("cover.img"), b"cover").unwrap();
        std::fs::create_dir(dir.path().join("contributors.svg")).unwrap();

        let report = clear_cache();
        assert_eq!(report.removed, 2);
        assert!(!report.incomplete);
        assert_eq!(report.refused, 0);
    }

    /// 跑满一个轮询周期，返回每个 tick 的 `poll` 结果。
    fn advance(
        watcher: &mut DeviceWatcher,
        probe: &mut impl FnMut() -> Option<String>,
    ) -> Vec<Option<String>> {
        (0..DEVICE_POLL_TICKS)
            .map(|_| watcher.poll(probe))
            .collect()
    }

    /// 播完上报的收口：四种组合都要咬住，尤其是「跳转在途中」不能被判成播完。
    ///
    /// 音频线程还没取到 Seek 时，旧的空 Player 不能再次上报完成；
    /// 否则 UI 会消费新事件并自动下一首，正是 issue #50 的复现路径。
    #[test]
    fn completion_report_is_held_while_a_seek_is_pending() {
        // 跳转在途中：压住，快照不动。
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            seek_pending: true,
            ..Default::default()
        }));
        assert!(!report_completion_if_needed(&state, true, false));
        {
            let snap = state.lock().unwrap();
            assert!(!snap.finished, "跳转在途中不能报播完");
            assert_eq!(snap.finished_seq, 0);
        }

        // 已经报过：不重复报。
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        assert!(!report_completion_if_needed(&state, true, true));
        assert_eq!(state.lock().unwrap().finished_seq, 0);

        // 正常播完：报一次，顺手把 playing 清掉。
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            playing: true,
            ..Default::default()
        }));
        assert!(report_completion_if_needed(&state, true, false));
        {
            let snap = state.lock().unwrap();
            assert!(snap.finished && !snap.playing);
            assert_eq!(snap.finished_seq, 1);
        }

        // 还没播完：不报。
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        assert!(!report_completion_if_needed(&state, false, false));
        assert_eq!(state.lock().unwrap().finished_seq, 0);
    }

    fn seek_fixture() -> (PlaybackEngine, std::sync::mpsc::Receiver<Command>) {
        let (tx, rx) = channel();
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot {
                track_id: "track".into(),
                load_seq: 2,
                finished: true,
                finished_seq: 4,
                position_seconds: 120.0,
                duration_seconds: 120.0,
                ..Default::default()
            })),
            next_load: AtomicU64::new(3),
            eq: Arc::new(EqControl::new()),
        };
        (engine, rx)
    }

    #[test]
    fn stale_lyric_seek_does_not_change_progress_or_send_a_command() {
        let (engine, rx) = seek_fixture();
        assert!(!engine.seek_for_track("other", 2, 30.0));
        assert!(!engine.seek_for_track("track", 1, 30.0));
        assert!(!engine.seek_for_track("track", 2, f64::NAN));
        let snap = engine.snapshot();
        assert_eq!(snap.position_seconds, 120.0);
        assert!(snap.finished && !snap.seek_pending);
        assert_eq!(snap.seek_seq, 0);
        assert!(rx.try_recv().is_err());
        assert!(engine.seek_for_track("track", 2, 12.345));
        assert_eq!(engine.snapshot().position_seconds, 12.345);
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Seek {
                load_seq: 2,
                seconds: 12.345,
                ..
            })
        ));
    }

    #[test]
    fn seek_immediately_invalidates_finished_before_audio_thread_runs() {
        let (engine, rx) = seek_fixture();
        engine.seek(10.0);

        let snap = engine.snapshot();
        assert!(!snap.finished);
        assert!(snap.seek_pending);
        assert_eq!(snap.seek_seq, 1);
        assert_eq!(snap.position_seconds, 10.0);
        assert!(matches!(
            rx.try_recv(),
            Ok(Command::Seek {
                seconds: 10.0,
                ref track_id,
                load_seq: 2,
            }) if track_id == "track"
        ));
    }

    #[test]
    fn seek_completion_updates_snapshot_without_replaying_finished_event() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            track_id: "track".into(),
            error: "old".into(),
            finished: true,
            seek_pending: true,
            ..Default::default()
        }));

        mark_seek_succeeded(&state, 42.0, true);

        let snap = state.lock().unwrap();
        assert!(!snap.seek_pending);
        assert!(!snap.finished);
        assert!(snap.error.is_empty());
        assert!(snap.playing);
        assert_eq!(snap.position_seconds, 42.0);
    }

    #[test]
    fn failed_seek_does_not_leave_a_completion_to_be_reported_again() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            seek_pending: true,
            playing: true,
            ..Default::default()
        }));

        mark_seek_failed(&state, "cannot rebuild".into());

        let snap = state.lock().unwrap();
        assert!(!snap.seek_pending);
        assert!(!snap.finished);
        assert!(!snap.playing);
        assert_eq!(snap.error, "cannot rebuild");
        assert_eq!(snap.error_seq, 1);
    }

    #[test]
    fn device_watcher_reports_each_switch_exactly_once() {
        let device = std::rc::Rc::new(std::cell::RefCell::new(Some("wasapi:speakers".to_string())));
        let mut watcher = DeviceWatcher::new(device.borrow().clone());
        let mut probe = || device.borrow().clone();

        // 没换设备：一个周期内一次都不报。
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));

        // 切到 USB 耳机：只在真正探测的那一个 tick 报一次候选。
        *device.borrow_mut() = Some("wasapi:usb-headset".to_string());
        let ticks = advance(&mut watcher, &mut probe);
        let changed: Vec<String> = ticks.iter().flatten().cloned().collect();
        assert_eq!(changed, vec!["wasapi:usb-headset".to_string()]);

        // 开流成功、基线提交之后不再重复报（否则会持续重建输出）。
        watcher.reset(changed[0].clone());
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));
    }

    #[test]
    fn device_watcher_ignores_unknown_start_and_transient_failures() {
        let device: std::rc::Rc<std::cell::RefCell<Option<String>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        // 启动时没有默认设备：首次探测到设备只做采纳，不算切换。
        let mut watcher = DeviceWatcher::new(None);
        let mut probe = || device.borrow().clone();
        *device.borrow_mut() = Some("coreaudio:builtin".to_string());
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));

        // 探测失败（一瞬间拿不到默认设备）不能把正在播的歌打断。
        *device.borrow_mut() = None;
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));

        // 设备回来且没变：不报切换。
        *device.borrow_mut() = Some("coreaudio:builtin".to_string());
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));

        // 真正换成 AirPods 才报。
        *device.borrow_mut() = Some("coreaudio:airpods".to_string());
        assert_eq!(
            advance(&mut watcher, &mut probe)
                .iter()
                .filter(|tick| tick.is_some())
                .count(),
            1
        );
    }

    #[test]
    fn device_watcher_reset_takes_the_current_device_as_baseline() {
        let device = std::rc::Rc::new(std::cell::RefCell::new(Some("wasapi:speakers".to_string())));
        let mut watcher = DeviceWatcher::new(Some("wasapi:speakers".to_string()));
        let mut probe = || device.borrow().clone();

        // 自动重连已经处理过这次切换：对齐基线后，轮询不再把它算成一次新切换。
        *device.borrow_mut() = Some("wasapi:usb-headset".to_string());
        watcher.reset("wasapi:usb-headset".to_string());
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));

        // 之后再真的换设备，仍然恰好报一次。
        *device.borrow_mut() = Some("wasapi:bluetooth".to_string());
        assert_eq!(
            advance(&mut watcher, &mut probe)
                .iter()
                .filter(|tick| tick.is_some())
                .count(),
            1
        );
    }

    /// 开流失败时基线不能先提交，否则下一次轮询会把它当成「没变化」，再也不重试。
    #[test]
    fn device_watcher_retries_a_switch_until_the_caller_commits_it() {
        let device = std::rc::Rc::new(std::cell::RefCell::new(Some("wasapi:speakers".to_string())));
        let mut watcher = DeviceWatcher::new(Some("wasapi:speakers".to_string()));
        let mut probe = || device.borrow().clone();

        *device.borrow_mut() = Some("wasapi:usb-headset".to_string());
        let first: Vec<String> = advance(&mut watcher, &mut probe)
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(first, vec!["wasapi:usb-headset".to_string()]);

        // 开流失败：调用方不 reset。下一轮还要报同一个候选，不能当成没变化。
        let second: Vec<String> = advance(&mut watcher, &mut probe)
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(
            second,
            vec!["wasapi:usb-headset".to_string()],
            "失败后要能重试"
        );

        // 开流成功：提交基线，之后不再报。
        watcher.reset("wasapi:usb-headset".to_string());
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));
    }

    /// 重连后 probe 失败：基线置空（待对齐），下一次探测只采纳，不算切换。
    #[test]
    fn device_watcher_reset_unknown_adopts_the_next_device_without_a_switch() {
        let mut watcher = DeviceWatcher::new(Some("wasapi:speakers".to_string()));
        let mut probe = || Some("wasapi:usb-headset".to_string());

        watcher.reset_unknown();
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|tick| tick.is_none()));
    }

    #[test]
    fn watchdog_reports_stalls_but_not_pauses_or_normal_progress() {
        let now = std::time::Instant::now();
        let mut watchdog = OutputWatchdog::new(now);
        assert!(!watchdog.stalled(0.0, true, now + std::time::Duration::from_secs(14)));
        assert!(watchdog.stalled(0.0, true, now + std::time::Duration::from_secs(15)));
        assert!(!watchdog.stalled(0.0, false, now + std::time::Duration::from_secs(100)));
        assert!(!watchdog.stalled(0.0, true, now + std::time::Duration::from_secs(101)));
        assert!(!watchdog.stalled(2.0, true, now + std::time::Duration::from_secs(115)));
        assert!(!watchdog.stalled(3.0, true, now + std::time::Duration::from_secs(129)));
    }

    #[test]
    fn saved_volume_and_explicit_override_are_sanitized() {
        assert_eq!(initial_volume(0.37, None), 0.37);
        assert_eq!(initial_volume(0.0, None), 0.0);
        assert_eq!(initial_volume(0.37, Some("0")), 0.0);
        assert_eq!(initial_volume(0.37, Some("NaN")), 0.37);
        assert_eq!(initial_volume(0.37, Some("bad")), 0.37);
        assert_eq!(initial_volume(3.0, None), 1.0);
    }

    /// 测试里到处要用的那份装载描述：档位未知、非试听、按路径拿租约。
    fn cached_track(path: &std::path::Path) -> CachedTrack {
        CachedTrack {
            path: path.to_path_buf(),
            quality: "test".into(),
            preview: false,
            quality_rank: None,
            checked_rank: None,
            unknown_probe: None,
            preview_retry_blocked: false,
            lease: crate::cache::CacheLease::acquire(path),
        }
    }

    fn test_eq_control() -> Arc<EqControl> {
        Arc::new(EqControl::new())
    }

    fn eq_settings(enabled: bool, bands: [f32; 10]) -> EqSettings {
        EqSettings {
            enabled,
            preset: "custom".to_string(),
            bands: crate::eq::BandGains(bands),
            ..Default::default()
        }
    }

    fn single_band_1k() -> EqSettings {
        eq_settings(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0])
    }

    fn eight_k_band() -> EqSettings {
        eq_settings(true, [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0])
    }

    #[test]
    fn audio_thread_acknowledges_failed_loads_and_accepts_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.m4a");
        std::fs::write(&path, b"not an audio file").unwrap();
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_opens = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |_| {
                worker_opens.fetch_add(1, Ordering::SeqCst);
                Err(rodio::DeviceSinkError::NoDevice)
            },
            || None,
        );
        for _ in 0..2 {
            let cached = cached_track(&path);
            let seq = engine.load(
                TrackItem {
                    id: "invalid".into(),
                    ..Default::default()
                },
                cached,
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while engine.snapshot().load_seq != seq && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let snap = engine.snapshot();
            assert_eq!(snap.load_seq, seq);
            assert!(!snap.error.is_empty());
            assert!(!snap.playing && !snap.finished);
        }
        // 启动一次、两次装载各重试一次，失败没有把设备恢复永久锁死。
        assert_eq!(opens.load(Ordering::SeqCst), 3);
    }

    /// 一段能真正解码的 16-bit PCM 单声道 WAV。
    ///
    /// 仓库里没有音频素材，测试运行期现造一段，避免提交二进制文件。
    fn test_wav(seconds: u32) -> Vec<u8> {
        const RATE: u32 = 8_000;
        let frames = RATE * seconds;
        let data_len = frames * 2;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // 单声道
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 2).to_le_bytes()); // 字节率
        wav.extend_from_slice(&2u16.to_le_bytes()); // 块对齐
        wav.extend_from_slice(&16u16.to_le_bytes()); // 位深
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let sample = ((frame % 100) as i16 - 50) * 200;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }

    /// 指定采样率 / 声道的 16-bit PCM WAV：1 kHz 余弦，幅度 0.5，奇数声道反相。
    fn test_wav_at(rate: u32, channels: u16, seconds: u32) -> Vec<u8> {
        let channels = channels.max(1);
        let frames = rate * seconds;
        let data_len = frames * u32::from(channels) * 2;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        wav.extend_from_slice(&(channels * 2).to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let phase = 2.0 * std::f32::consts::PI * 1000.0 * frame as f32 / rate as f32;
            let base = 0.5 * phase.cos();
            for channel in 0..channels {
                let value = if channel % 2 == 0 { base } else { -base };
                let sample = (value * 32767.0).round() as i16;
                wav.extend_from_slice(&sample.to_le_bytes());
            }
        }
        wav
    }

    /// 没有声卡的 CI 也能把「装载成功」跑到：只挂一个 mixer，没有系统流。
    ///
    /// 拉样本的线程按 8kHz 实时节奏走，否则整段音频会在一瞬间被「播完」。
    fn fake_output() -> AudioOutput {
        fake_output_with_id(None)
    }

    fn fake_output_with_id(device_id: Option<&str>) -> AudioOutput {
        fake_output_at_with_id(8_000, 2, device_id)
    }

    fn fake_output_at_with_id(rate: u32, channels: u16, device_id: Option<&str>) -> AudioOutput {
        let channels = rodio::ChannelCount::new(channels.max(1)).expect("channels");
        let rate = rodio::SampleRate::new(rate.max(1)).expect("rate");
        let (mixer, mut source) = rodio::mixer::mixer(channels, rate);
        let samples_per_tick = (rate.get() as usize / 50).max(1) * channels.get() as usize;
        std::thread::spawn(move || loop {
            for _ in 0..samples_per_tick {
                if source.next().is_none() {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        });
        AudioOutput::detached_with_id(mixer, device_id.map(str::to_string))
    }

    fn engine_with_manual_output(
        rate: u32,
        channels: u16,
    ) -> (PlaybackEngine, Arc<Mutex<Vec<rodio::mixer::MixerSource>>>) {
        let (engine, sources, _opens) = engine_with_manual_output_counted(rate, channels);
        (engine, sources)
    }

    fn engine_with_manual_output_counted(
        rate: u32,
        channels: u16,
    ) -> (
        PlaybackEngine,
        Arc<Mutex<Vec<rodio::mixer::MixerSource>>>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let sources: Arc<Mutex<Vec<rodio::mixer::MixerSource>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sources_for_open = sources.clone();
        let opens_for_open = opens.clone();
        let engine = PlaybackEngine::with_output(
            1.0,
            move |_| {
                opens_for_open.fetch_add(1, Ordering::SeqCst);
                let channels = rodio::ChannelCount::new(channels).expect("channels");
                let rate = rodio::SampleRate::new(rate).expect("rate");
                let (mixer, source) = rodio::mixer::mixer(channels, rate);
                sources_for_open.lock().unwrap().push(source);
                Ok(AudioOutput::detached_with_id(mixer, None))
            },
            || None,
        );
        engine.set_volume(1.0);
        (engine, sources, opens)
    }

    fn drain_mixer_samples(source: &mut rodio::mixer::MixerSource, frames: usize) -> Vec<f32> {
        let channels = source.channels().get() as usize;
        let mut samples = Vec::with_capacity(frames * channels);
        for _ in 0..frames * channels {
            match source.next() {
                Some(sample) => samples.push(sample),
                None => break,
            }
        }
        samples
    }

    fn load_tone(
        engine: &PlaybackEngine,
        path: &std::path::Path,
        id: &str,
        duration_seconds: i64,
    ) -> PlaybackSnapshot {
        let seq = engine.load(
            TrackItem {
                id: id.into(),
                duration_seconds,
                ..Default::default()
            },
            cached_track(path),
        );
        let snap = wait_for(engine, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty(), "装载失败：{}", snap.error);
        snap
    }

    /// 装载一首测试音并冲掉开头 4800 帧，返回可继续拉取的 mixer 源。
    fn load_tone_and_drain(
        engine: &PlaybackEngine,
        sources: &Arc<Mutex<Vec<rodio::mixer::MixerSource>>>,
        path: &std::path::Path,
        id: &str,
        duration_seconds: i64,
    ) -> rodio::mixer::MixerSource {
        let _ = load_tone(engine, path, id, duration_seconds);
        let mut guard = sources.lock().unwrap();
        let mut source = guard.remove(0);
        drop(guard);
        let _ = drain_mixer_samples(&mut source, 4_800);
        source
    }

    fn wait_for(
        engine: &PlaybackEngine,
        mut done: impl FnMut(&PlaybackSnapshot) -> bool,
    ) -> PlaybackSnapshot {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let snap = engine.snapshot();
            if done(&snap) || std::time::Instant::now() >= deadline {
                return snap;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// 等下一轮设备探测，并用一条音量命令确认这轮 poll 的候选处理已经收尾。
    ///
    /// `poll` 里先加 probe 计数，候选的开流/重建在返回后才做；只等计数会有一个
    /// 很窄的窗口：测试先看到计数就去读 `opens`，可能还没走到候选处理。音量命令
    /// 排在音频线程下一轮命令读取里，等到回执就说明这一轮 poll 已经处理完。
    fn wait_for_next_probe(
        engine: &PlaybackEngine,
        probes: &std::sync::atomic::AtomicUsize,
        message: &str,
    ) {
        let settled = probes.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && probes.load(Ordering::SeqCst) == settled {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(probes.load(Ordering::SeqCst) > settled, "{message}");
        ack_volume_after_command(engine, "设备探测后的音量回执没有回来");
    }

    /// 发一条与当前音量不同的音量命令并等回执，用来确认音频线程已处理完前面的命令。
    fn ack_volume_after_command(engine: &PlaybackEngine, message: &str) {
        let current = engine.snapshot().volume;
        let mut ack = 0.42;
        while (ack - current).abs() < 0.001 {
            ack += 0.01;
        }
        engine.set_volume(ack);
        let snap = wait_for(engine, |snap| (snap.volume - ack).abs() < 0.001);
        assert!((snap.volume - ack).abs() < 0.001, "{message}");
    }

    /// A 装载成功后切到坏歌：装载失败，再拖进度条不能拿 A 的旧路径重建播放器。
    #[test]
    fn seek_after_failed_load_does_not_reopen_previous_track() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.wav");
        std::fs::write(&path_a, test_wav(5)).unwrap();
        // 坏文件 → 解码失败，和真实切歌失败的出口一致。
        let path_b = dir.path().join("b-broken.wav");
        std::fs::write(&path_b, b"not an audio file").unwrap();

        let engine = PlaybackEngine::with_output(0.0, |_| Ok(fake_output()), || None);
        let load = |id: &str, path: &std::path::Path| {
            engine.load(
                TrackItem {
                    id: id.into(),
                    duration_seconds: 5,
                    ..Default::default()
                },
                cached_track(path),
            )
        };

        let seq_a = load("a", &path_a);
        let snap = wait_for(&engine, |snap| snap.load_seq == seq_a);
        assert_eq!(snap.track_id, "a");
        assert!(snap.error.is_empty(), "A 应该装载成功：{}", snap.error);
        assert!(snap.playing, "A 装载后应该在播放");

        let seq_b = load("b", &path_b);
        let snap = wait_for(&engine, |snap| snap.load_seq == seq_b);
        assert_eq!(snap.track_id, "b");
        assert!(!snap.error.is_empty(), "B 的文件解不开，应该装载失败");
        assert!(!snap.playing);

        let load_error_seq = snap.error_seq;
        engine.seek(1.0);
        let snap = wait_for(&engine, |snap| !snap.seek_pending);
        assert!(!snap.seek_pending, "seek 在期限内没有处理完");
        // 多等几个 tick，确认没有出现「界面显示 B、声音是 A」。
        std::thread::sleep(std::time::Duration::from_millis(150));
        let snap = engine.snapshot();
        assert!(
            snap.error_seq > load_error_seq,
            "seek 应该被明确拒绝并写一条新错误，而不是拿 A 的缓存路径重新开播"
        );
        assert!(!snap.playing, "不能播出上一首 A 的声音");
    }

    /// 重建播放器不能在等音频回调的地方卡住：输出已经死了（没有线程拉样本）时，
    /// 旧写法里的 `Player::try_seek` 会永远停在 `feedback.recv()`。
    #[test]
    fn rebuild_does_not_wait_for_a_dead_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, source) = rodio::mixer::mixer(channels, rate);
        // 保留消费者但一次也不拉：模拟「音频回调已经停了」。
        let _keep_alive = source;

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = rebuild_player_at(
                &mixer,
                &path,
                std::time::Duration::from_secs(3),
                0.0,
                false,
                &test_eq_control(),
            );
            let _ = tx.send(result.is_ok());
        });

        let returned = rx.recv_timeout(std::time::Duration::from_secs(1));
        assert!(
            matches!(&returned, Ok(true)),
            "重建不能在等音频回调时卡住：{returned:?}"
        );
    }

    #[test]
    fn rebuild_player_at_seeks_on_frame_boundary_for_stereo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.wav");
        std::fs::write(&path, test_wav_at(8_000, 2, 1)).unwrap();
        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, mut source) = rodio::mixer::mixer(channels, rate);
        let _player = rebuild_player_at(
            &mixer,
            &path,
            std::time::Duration::from_millis(500),
            1.0,
            false,
            &test_eq_control(),
        )
        .expect("重建应该成功");
        // player.play() 后要等下一次 periodic_access 才解除暂停，先多拉一点，
        // 再找第一帧非静音样本；断言的是 seek 后左右声道符号，不是拉取次数。
        let samples = drain_mixer_samples(&mut source, 256);
        let first = samples
            .as_chunks::<2>()
            .0
            .iter()
            .position(|frame| frame[0].abs() > 0.1 || frame[1].abs() > 0.1)
            .expect("seek 后应尽快出声");
        let frame = &samples[first * 2..first * 2 + 2];
        // 0.5 s 处 1 kHz 余弦为 +1：左 +0.5、右 -0.5；奇偏移会让左右互换。
        assert!(
            frame[0] > 0.1,
            "左声道应为正，实际 {}（seek 后左右声道可能互换）",
            frame[0]
        );
        assert!(
            frame[1] < -0.1,
            "右声道应为负，实际 {}（seek 后左右声道可能互换）",
            frame[1]
        );
    }

    /// 重建后第一帧还没被拉到时，`sync_progress` 不能把快照里的 seek 目标写回 0。
    #[test]
    fn sync_progress_does_not_write_zero_before_the_first_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, source) = rodio::mixer::mixer(channels, rate);
        let _keep_alive = source;
        let player = rebuild_player_at(
            &mixer,
            &path,
            std::time::Duration::from_secs(3),
            1.0,
            false,
            &test_eq_control(),
        )
        .expect("重建应该成功");
        assert!(player.get_pos().is_zero(), "没有回调时 get_pos 应该还是 0");

        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            position_seconds: 0.03,
            ..Default::default()
        }));
        sync_progress(&state, &player, std::time::Duration::ZERO);
        assert_eq!(
            state.lock().unwrap().position_seconds,
            0.03,
            "第一帧之前不能把小 seek 目标写回 0"
        );
    }

    /// 重建后、第一帧之前设备又失效：续播位置要取快照里的 seek 目标，不能接回 0。
    #[test]
    fn resume_point_uses_the_snapshot_before_the_first_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, source) = rodio::mixer::mixer(channels, rate);
        let _keep_alive = source;
        let player = rebuild_player_at(
            &mixer,
            &path,
            std::time::Duration::from_secs(3),
            1.0,
            false,
            &test_eq_control(),
        )
        .expect("重建应该成功");
        assert!(player.get_pos().is_zero(), "没有回调时 get_pos 应该还是 0");

        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            position_seconds: 0.03,
            ..Default::default()
        }));
        let resume = resume_point(&Some(player), &state, std::time::Duration::ZERO)
            .expect("有播放器就该有续播点");
        assert_eq!(
            resume.position,
            std::time::Duration::from_secs_f64(0.03),
            "第一帧之前要按快照里的小 seek 目标续播"
        );
    }

    #[test]
    fn sync_progress_subtracts_nonzero_latency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, mut source) = rodio::mixer::mixer(channels, rate);
        let player = rebuild_player_at(
            &mixer,
            &path,
            std::time::Duration::ZERO,
            1.0,
            false,
            &test_eq_control(),
        )
        .expect("重建应该成功");
        // 拉 0.5 秒（8kHz 立体声 = 4000 帧）进输出缓冲。
        let _ = drain_mixer_samples(&mut source, 4_000);
        let position = player.get_pos().as_secs_f64();
        assert!(
            (position - 0.5).abs() < 0.05,
            "拉取后 get_pos 应接近 0.5 秒：{position}"
        );

        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        sync_progress(&state, &player, std::time::Duration::from_millis(200));
        let snap = state.lock().unwrap();
        assert!(
            (snap.position_seconds - 0.3).abs() < 0.05,
            "进度没有扣掉 200ms 延迟：{}",
            snap.position_seconds
        );
    }

    #[test]
    fn sync_progress_and_resume_point_never_go_negative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, mut source) = rodio::mixer::mixer(channels, rate);
        let player = rebuild_player_at(
            &mixer,
            &path,
            std::time::Duration::ZERO,
            1.0,
            false,
            &test_eq_control(),
        )
        .expect("重建应该成功");
        let _ = drain_mixer_samples(&mut source, 4_000);

        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        sync_progress(&state, &player, std::time::Duration::from_secs(1));
        let snap = state.lock().unwrap();
        assert_eq!(snap.position_seconds, 0.0, "大延迟不能把进度条写成负数");

        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            position_seconds: 0.03,
            ..Default::default()
        }));
        let resume = resume_point(&Some(player), &state, std::time::Duration::from_secs(1))
            .expect("有播放器就该有续播点");
        assert_eq!(
            resume.position,
            std::time::Duration::from_secs_f64(0.03),
            "延迟盖过 get_pos 时要退回快照里的目标位置"
        );
    }

    /// 音频线程在死输出上 seek：必须在固定时间内回到「seek 完成」，不能永久卡住。
    #[test]
    fn seek_on_a_dead_output_returns_to_the_ui() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let keep: Arc<Mutex<Vec<rodio::mixer::MixerSource>>> = Arc::new(Mutex::new(Vec::new()));
        let keep_in_open = keep.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |_| {
                let channels = rodio::ChannelCount::new(2).expect("2 channels");
                let rate = rodio::SampleRate::new(8_000).expect("8kHz");
                let (mixer, source) = rodio::mixer::mixer(channels, rate);
                // 保留消费者但不拉：这个输出永远不会回调。
                keep_in_open.lock().unwrap().push(source);
                Ok(AudioOutput::detached_with_id(mixer, None))
            },
            || None,
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == sequence);
        assert!(snap.error.is_empty(), "装载不该失败：{}", snap.error);

        engine.seek(3.0);
        let snap = wait_for(&engine, |snap| !snap.seek_pending);
        assert!(!snap.seek_pending, "seek 在期限内没有返回");
        assert!(
            snap.error.is_empty(),
            "死输出上 seek 不该报错：{}",
            snap.error
        );
        assert!(
            (snap.position_seconds - 3.0).abs() < 0.5,
            "seek 位置不对：{}",
            snap.position_seconds
        );
    }

    /// 重建后的第一拍不能把进度条写回 0。
    #[test]
    fn seek_rebuilds_at_the_requested_position_without_falling_back_to_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let engine = PlaybackEngine::with_output(0.0, |_| Ok(fake_output()), || None);
        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        assert!(snap.error.is_empty(), "装载不该失败：{}", snap.error);

        engine.seek(3.0);
        // 从发出 seek 就开始采样：闪回 0 发生在重建后的第一拍，不能等位置到了 3 秒才看。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut landed = false;
        while std::time::Instant::now() < deadline {
            let snap = engine.snapshot();
            assert!(snap.error.is_empty(), "seek 报错了：{}", snap.error);
            assert!(
                snap.position_seconds > 2.0,
                "seek 后进度闪回了 0：{}",
                snap.position_seconds
            );
            if !snap.seek_pending && (snap.position_seconds - 3.0).abs() < 0.5 {
                landed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(landed, "seek 没有落在 3 秒附近");

        // 快照位置是 seek()/mark_seek_succeeded 写进去的；这里再证明播放头真的从 3 秒往前走。
        let snap = wait_for(&engine, |snap| snap.position_seconds > 3.05);
        assert!(
            snap.position_seconds > 3.05,
            "seek 后播放头没有继续走：{}",
            snap.position_seconds
        );
    }

    #[test]
    fn disconnected_worker_acknowledges_loads_and_releases_their_leases() {
        let (tx, rx) = channel();
        drop(rx);
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot::default())),
            next_load: AtomicU64::new(1),
            eq: Arc::new(EqControl::new()),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cached.m4a");
        std::fs::write(&path, b"cached").unwrap();
        let cached = cached_track(&path);
        let seq = engine.load(
            TrackItem {
                id: "failed".into(),
                ..Default::default()
            },
            cached,
        );
        let snap = engine.snapshot();
        assert_eq!(snap.load_seq, seq);
        assert_eq!(snap.track_id, "failed");
        assert!(!snap.playing && !snap.finished && !snap.error.is_empty());
        assert_eq!(crate::cache::clear_in(dir.path()).removed, 1);
    }

    #[test]
    fn load_failure_acknowledges_the_request_and_clears_finished() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            finished: true,
            playing: true,
            ..Default::default()
        }));
        let track = TrackItem {
            id: "failed-track".into(),
            ..Default::default()
        };
        load_failed(&state, &track, 42, "device unavailable".into());
        let snap = state.lock().unwrap();
        assert_eq!(snap.load_seq, 42);
        assert_eq!(snap.track_id, track.id);
        assert!(!snap.playing && !snap.finished);
        assert!(!snap.error.is_empty());
        assert_eq!(snap.error_seq, 1);
    }

    #[test]
    fn stop_and_forget_clears_the_snapshot_immediately() {
        // 命令是异步的：这里没有音频线程消费，`stop_and_forget` 返回时快照
        // 必须已经被同步清空。`_rx` 要活到测试结束；写成 `_` 会立刻丢掉接收端，
        // send 失败走 `record_error`，playing/finished 的断言就测不出同步清。
        let (tx, _rx) = channel();
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot {
                track_id: "old-account".into(),
                title: "旧账号的歌".into(),
                playing: true,
                position_seconds: 12.0,
                duration_seconds: 180.0,
                quality: "无损".into(),
                quality_rank: Some(3),
                preview: true,
                finished: true,
                seek_pending: true,
                error: "旧账号的错误".into(),
                ..Default::default()
            })),
            next_load: AtomicU64::new(1),
            eq: Arc::new(EqControl::new()),
        };
        // 不等任何人：返回的这一刻快照就必须已经是空的。种进去的每个字段
        // 都带非默认值，清空的每一行被删这里都会红。
        engine.stop_and_forget();
        let soon = engine.snapshot();
        assert!(
            soon.track_id.is_empty(),
            "发命令之前就要清掉曲目身份，音频线程收不到命令也算数"
        );
        assert!(soon.title.is_empty(), "标题跟曲目身份一起清");
        assert!(soon.quality.is_empty(), "档位文案跟曲目身份一起清");
        assert_eq!(soon.quality_rank, None, "档位分数跟曲目身份一起清");
        assert!(!soon.preview, "试听标记跟曲目身份一起清");
        assert_eq!(soon.duration_seconds, 0.0, "时长跟曲目身份一起清");
        assert!(!soon.playing, "在播状态同步归零");
        assert!(!soon.finished, "完成标记同步归零");
        assert!(!soon.seek_pending, "跳转中标记同步归零");
        assert_eq!(soon.position_seconds, 0.0, "进度同步归零");
        assert!(soon.error.is_empty(), "旧账号的错误文案跟曲目身份一起清");
    }

    #[test]
    fn stop_and_forget_clears_snapshot_when_worker_already_exited() {
        // 回归：音频线程已退出时发送失败，同步那遍清空就是唯一会生效的清；
        // 清完再写回「请重启应用」，两者都不能少。
        let (tx, rx) = channel();
        drop(rx);
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot {
                track_id: "old-account".into(),
                ..Default::default()
            })),
            next_load: AtomicU64::new(1),
            eq: Arc::new(EqControl::new()),
        };
        engine.stop_and_forget();
        let snap = engine.snapshot();
        assert!(
            snap.track_id.is_empty(),
            "send 失败时同步那遍也要把曲目身份清掉"
        );
        assert_eq!(
            snap.forget_seq, 1,
            "没有音频线程推进序号，忘掉要当场算落地，闸门才不会被永久卡住"
        );
        // send 失败会走 set_error 记一条错误文案：既有兜底行为，这里只确认它还活着。
        assert!(!snap.error.is_empty());
    }

    #[test]
    fn stop_and_forget_requests_advance_before_previous_stop_lands() {
        // 连续两次 reset（登出后马上登录）：第一个 Stop 还没落地，第二次也
        // 必须拿到更大的目标，否则第二个闸门会被第一个 Stop 提前打开。
        let (tx, _rx) = channel();
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot {
                track_id: "old-account".into(),
                ..Default::default()
            })),
            next_load: AtomicU64::new(1),
            eq: Arc::new(EqControl::new()),
        };
        let first = engine.stop_and_forget();
        let second = engine.stop_and_forget();
        assert_eq!(first, 1);
        assert_eq!(second, 2, "第二个目标不能和未落地的第一个相同");
        let snap = engine.snapshot();
        assert_eq!(snap.forget_seq, 0, "没有音频线程，序号还没落地");
        assert_eq!(snap.forget_requested, 2);
    }

    #[test]
    fn stop_and_forget_beats_a_queued_load() {
        // 回归：换号瞬间恰有一条已进队、未处理的 Load。忘掉的动作必须排在
        // 它之后（音频线程同一把锁里清），否则旧曲目会被写回快照、按新账号
        // 重新起报。
        let engine =
            PlaybackEngine::with_output(1.0, |_| Err(rodio::DeviceSinkError::NoDevice), || None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued.m4a");
        std::fs::write(&path, b"queued").unwrap();
        let cached = cached_track(&path);
        engine.load(
            TrackItem {
                id: "old-account".into(),
                ..Default::default()
            },
            cached,
        );
        // Load 还在队列里就发忘掉：命令队列 FIFO，忘掉会排在 Load 之后处理。
        engine.stop_and_forget();
        // 等终态：Load 已处理（load_seq 前进）、快照为空、Stop 已落地
        // （forget_seq 前进）。次序由命令队列 FIFO 保证，这里按住最终结果。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let snap = engine.snapshot();
            if (snap.load_seq >= 1
                && snap.forget_seq >= 1
                && snap.track_id.is_empty()
                && !snap.playing)
                || std::time::Instant::now() > deadline
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let snap = engine.snapshot();
        assert!(snap.load_seq >= 1, "排队的 Load 要先于断言被处理");
        assert!(
            snap.forget_seq >= 1,
            "Stop 没落地（或等待超时），忘掉序号应当已经推进"
        );
        assert!(
            snap.track_id.is_empty(),
            "排队的旧装载不能在忘掉之后写回曲目身份"
        );
        assert!(snap.title.is_empty());
        assert!(!snap.playing && !snap.finished);
    }

    #[test]
    fn progress_label_formats() {
        let snap = PlaybackSnapshot {
            position_seconds: 65.4,
            duration_seconds: 236.6,
            ..Default::default()
        };
        assert_eq!(snap.progress_label(), "01:05 / 03:56");
    }

    #[test]
    fn buffer_underrun_is_logged_while_device_loss_asks_for_a_reconnect() {
        // 回归：ALSA 欠载只是一次抖动，cpal 会 try_recover 接着播，不能当成设备失效；
        // 设备真的没了才写重连信号，由播放线程决定重试还是报错。
        let failures: OutputErrors = Arc::new(Mutex::new(None));
        assert_eq!(
            record_stream_error(&rodio::cpal::StreamError::BufferUnderrun, &failures),
            "underrun"
        );
        assert!(
            failures.lock().unwrap().is_none(),
            "欠载不能触发重连，否则整首会停住"
        );

        assert_eq!(
            record_stream_error(&rodio::cpal::StreamError::DeviceNotAvailable, &failures),
            "device_lost"
        );
        assert_eq!(
            *failures.lock().unwrap(),
            Some(StreamFailure::DeviceLost),
            "设备丢了要交给自动重连，不能再直接停机"
        );

        // 流配置失效（WASAPI 换端点时的另一种报法）同样要求重建。
        let invalidated: OutputErrors = Arc::new(Mutex::new(None));
        assert_eq!(
            record_stream_error(&rodio::cpal::StreamError::StreamInvalidated, &invalidated),
            "device_lost"
        );
        assert_eq!(
            *invalidated.lock().unwrap(),
            Some(StreamFailure::DeviceLost)
        );

        // 其他后端错误没有可安全重连的路径：保持原来的停机报错。
        let backend: OutputErrors = Arc::new(Mutex::new(None));
        let error = rodio::cpal::StreamError::BackendSpecific {
            err: rodio::cpal::BackendSpecificError {
                description: "boom".to_string(),
            },
        };
        assert_eq!(record_stream_error(&error, &backend), "device_lost");
        assert_eq!(*backend.lock().unwrap(), Some(StreamFailure::Fatal));
    }

    #[test]
    fn reconnect_delay_backs_off_and_caps() {
        let millis: Vec<u128> = (0..6)
            .map(|attempt| reconnect_delay(attempt).as_millis())
            .collect();
        assert_eq!(millis, vec![150, 300, 600, 1200, 2400, 2400]);
    }

    #[test]
    fn device_loss_outcome_prefers_recover_then_finish_then_fail() {
        let resume = ResumePoint {
            position: std::time::Duration::from_secs(5),
            paused: false,
        };
        assert_eq!(
            device_loss_outcome(Some(resume), false, true),
            DeviceLossOutcome::Recover(resume)
        );
        assert_eq!(
            device_loss_outcome(Some(resume), false, false),
            DeviceLossOutcome::Fail
        );
        assert_eq!(
            device_loss_outcome(None, true, false),
            DeviceLossOutcome::Finish
        );
        assert_eq!(
            device_loss_outcome(None, false, false),
            DeviceLossOutcome::Fail
        );
    }

    /// 重连预算：一开就死不能无限重连，稳定播放够久才清零。
    #[test]
    fn reconnect_budget_counts_short_lived_resumes_and_resets_after_stable_play() {
        let now = std::time::Instant::now();
        let mut budget = ReconnectBudget::new();

        // 第一轮：接上后马上又死，每次「接上」都算用掉一次预算。
        assert!(budget.begin_recovery(now, false), "第一次失效要允许重连");
        for used in 1..RECONNECT_ATTEMPTS {
            budget.resumed(now);
            assert!(
                budget.begin_recovery(now + std::time::Duration::from_millis(200), false),
                "第 {used} 次接上后立刻失效，预算还没用完"
            );
        }
        budget.resumed(now);
        assert!(
            !budget.begin_recovery(now + std::time::Duration::from_millis(200), false),
            "一开就死不能无限重连"
        );

        // 重连窗口里再报一次失效：预算必须继续累加，不能因为还没接上就清零。
        let mut budget = ReconnectBudget::new();
        assert!(budget.begin_recovery(now, false));
        for _ in 1..RECONNECT_ATTEMPTS {
            assert!(budget.attempt_failed());
        }
        assert!(
            !budget.begin_recovery(now, true),
            "同一轮里的再次失效不能把预算清零"
        );

        // 先花掉两次预算，再稳定播放够久：下一轮要重新拿到满额 5 次。
        let mut budget = ReconnectBudget::new();
        assert!(budget.begin_recovery(now, false));
        assert!(budget.attempt_failed());
        assert!(budget.attempt_failed());
        budget.resumed(now);
        assert!(
            budget.begin_recovery(
                now + RECONNECT_STABLE + std::time::Duration::from_secs(1),
                false
            ),
            "稳定播放后失效要算新的一轮"
        );
        // 开输出失败同样用掉预算，用完就停。
        for _ in 1..RECONNECT_ATTEMPTS {
            assert!(budget.attempt_failed());
        }
        assert!(!budget.attempt_failed());
    }

    /// 重连窗口里按暂停：接回来时要保持暂停，界面也不能继续显示在播。
    #[test]
    fn recovery_pause_intent_survives_the_reconnect() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            playing: true,
            ..Default::default()
        }));
        let mut recovery = Some(DeviceRecovery::start(
            ResumePoint {
                position: std::time::Duration::from_secs(5),
                paused: false,
            },
            std::time::Instant::now(),
            reconnect_delay(0),
        ));

        set_recovery_paused(&mut recovery, &state, true);

        let step = recovery.expect("重连进度还在");
        assert!(step.resume.paused, "接回来时要保持暂停");
        assert!(!state.lock().unwrap().playing, "界面也要立刻显示暂停");
    }

    /// 前几次开不出输出、后来能开了：不能因为头几次失败就放弃。
    #[test]
    fn device_loss_retries_until_the_default_device_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                // 启动那次成功；重连的头两次新设备还没就绪，第三次才开出来。
                if attempt == 1 || attempt == 2 {
                    return Err(rodio::DeviceSinkError::NoDevice);
                }
                Ok(fake_output())
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        assert!(snap.error.is_empty(), "装载不该失败：{}", snap.error);
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.05);
        assert!(
            snap.position_seconds > 0.05,
            "等待进度增长超时：{}",
            snap.position_seconds
        );
        let before = snap.position_seconds;

        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut resumed = false;
        while std::time::Instant::now() < deadline {
            let snap = engine.snapshot();
            if opens.load(Ordering::SeqCst) >= 4 && snap.playing && snap.error.is_empty() {
                resumed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(resumed, "头几次开不出来也要接着试，最后接上");
        assert_eq!(
            opens.load(Ordering::SeqCst),
            4,
            "启动一次 + 两次失败 + 一次成功"
        );
        let snap = engine.snapshot();
        assert!(
            snap.position_seconds >= before - 0.05,
            "接上后要从原进度继续：before={before}, after={}",
            snap.position_seconds
        );
        // 接上不等于在走：再等它真的往前走一点。
        let resumed_at = snap.position_seconds;
        let snap = wait_for(&engine, |snap| snap.position_seconds > resumed_at + 0.05);
        assert!(
            snap.position_seconds > resumed_at + 0.05,
            "接上的播放器要真的在走：{resumed_at} -> {}",
            snap.position_seconds
        );
    }

    /// 播放中设备失效：自动换当前默认设备接回原位置，不惊动用户。
    #[test]
    fn device_loss_while_playing_reconnects_and_keeps_the_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                Ok(fake_output())
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        assert_eq!(snap.track_id, "a");
        assert!(snap.error.is_empty(), "装载不该失败：{}", snap.error);

        // 让进度真的走起来，再模拟设备当场没了。慢机器上别用固定 sleep 赌。
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.1);
        assert!(
            snap.position_seconds > 0.1,
            "等待进度增长超时：{}",
            snap.position_seconds
        );
        let before = snap.position_seconds;
        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw_error = false;
        let mut resumed = false;
        while std::time::Instant::now() < deadline {
            let snap = engine.snapshot();
            saw_error |= !snap.error.is_empty();
            if opens.load(Ordering::SeqCst) >= 2 && snap.playing && snap.error.is_empty() {
                resumed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(resumed, "设备恢复后要自动接上，不用用户再点播放");
        assert!(!saw_error, "重连期间不该先给用户弹「音频输出中断了」");
        let snap = engine.snapshot();
        assert!(
            snap.position_seconds >= before,
            "续播要从失效处接着放：before={before}, after={}",
            snap.position_seconds
        );
        // 光看「playing 是 true」不够：要证明接回来的播放器真的在走。
        let resumed_at = snap.position_seconds;
        let snap = wait_for(&engine, |snap| snap.position_seconds > resumed_at + 0.05);
        assert!(
            snap.position_seconds > resumed_at + 0.05,
            "接上的播放器要真的在走：{resumed_at} -> {}",
            snap.position_seconds
        );
    }

    /// 欠载只是抖动：不停播、不报错、不重开输出。
    #[test]
    fn buffer_underrun_does_not_interrupt_playback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                Ok(fake_output())
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        let opens_before = opens.load(Ordering::SeqCst);

        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        // 走真实的分类入口，跟 cpal 回调同一条路。
        record_stream_error(&rodio::cpal::StreamError::BufferUnderrun, &first);

        std::thread::sleep(std::time::Duration::from_millis(300));
        let snap = engine.snapshot();
        assert!(snap.error.is_empty(), "欠载不该给用户报错：{}", snap.error);
        assert!(snap.playing, "欠载不该停播");
        assert_eq!(
            opens.load(Ordering::SeqCst),
            opens_before,
            "欠载不该重开输出"
        );
    }

    /// 暂停时设备失效：输出照样重建，但不能自己出声，也不能把暂停位置弄丢。
    #[test]
    fn device_loss_while_paused_reconnects_without_sound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                Ok(fake_output())
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.05);
        assert!(
            snap.position_seconds > 0.05,
            "等待进度增长超时：{}",
            snap.position_seconds
        );
        engine.pause();
        let snap = wait_for(&engine, |snap| !snap.playing);
        assert!(snap.error.is_empty());
        let before = snap.position_seconds;

        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if opens.load(Ordering::SeqCst) >= 2 && engine.snapshot().error.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(opens.load(Ordering::SeqCst) >= 2, "暂停时也要把输出接回来");
        let snap = engine.snapshot();
        assert!(!snap.playing, "暂停态下设备恢复不能自己出声");
        assert!(snap.error.is_empty());
        assert!(
            (snap.position_seconds - before).abs() < 0.5,
            "暂停位置不能被重连丢掉或跳走：before={before}, after={}",
            snap.position_seconds
        );

        // 用户点播放：从原进度出声，不是从头开始。
        engine.play();
        let snap = wait_for(&engine, |snap| snap.playing);
        assert!(snap.playing, "点播放要能接上重建后的输出");
        assert!(
            snap.position_seconds >= before - 0.5,
            "点播放要从原进度出声：before={before}, after={}",
            snap.position_seconds
        );
    }

    /// 重连窗口里先暂停再拖进度条：重建后仍是暂停，位置落在跳转目标。
    #[test]
    fn seek_during_recovery_keeps_the_pause_intent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                // 启动成功；第一次重连故意失败，让重连窗口多开一会儿，
                // 好让暂停和拖进度条真的落在窗口里。
                if attempt == 1 {
                    return Err(rodio::DeviceSinkError::NoDevice);
                }
                Ok(fake_output())
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.05);
        assert!(
            snap.position_seconds > 0.05,
            "等待进度增长超时：{}",
            snap.position_seconds
        );

        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        // 先等重连真的发生（第一次尝试失败）：否则 pause/seek 打的还是旧播放器，
        // 三条断言照样全过，测的根本不是重连窗口。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && opens.load(Ordering::SeqCst) < 2 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            opens.load(Ordering::SeqCst) >= 2,
            "重连没有真的发生，用例没咬住窗口"
        );

        // 在重连窗口里按暂停，再拖到 12 秒。
        engine.pause();
        wait_for(&engine, |snap| !snap.playing);
        engine.seek(12.0);

        let snap = wait_for(&engine, |snap| !snap.seek_pending);
        assert!(!snap.seek_pending, "seek 在期限内没有处理完");
        assert!(!snap.playing, "拖进度条不能自己出声");
        assert!(
            (snap.position_seconds - 12.0).abs() < 1.0,
            "位置要落在跳转目标：{}",
            snap.position_seconds
        );
        assert!(snap.error.is_empty(), "不该报错：{}", snap.error);
    }

    /// 重连窗口里 seek 重建要继承暂停意图，不能一拖进度就自己出声。
    #[test]
    fn seek_inherits_the_pause_intent_from_recovery() {
        let state = Arc::new(Mutex::new(PlaybackSnapshot {
            playing: true,
            ..Default::default()
        }));
        let mut recovery = Some(DeviceRecovery::start(
            ResumePoint {
                position: std::time::Duration::from_secs(5),
                paused: false,
            },
            std::time::Instant::now(),
            reconnect_delay(0),
        ));
        set_recovery_paused(&mut recovery, &state, true);
        assert!(
            seek_keeps_paused(&recovery, &None),
            "重连窗口里暂停后拖进度条不能自己出声"
        );

        // 没有重连进度时按播放器现状；没有播放器就不出声。
        assert!(!seek_keeps_paused(&None, &None));
        let playing = Some(DeviceRecovery::start(
            ResumePoint {
                position: std::time::Duration::from_secs(5),
                paused: false,
            },
            std::time::Instant::now(),
            reconnect_delay(0),
        ));
        assert!(!seek_keeps_paused(&playing, &None));
    }

    /// 设备恰好在曲目播完那一拍失效：按播完上报，不能变成「报错停机」。
    #[test]
    fn device_loss_after_the_track_ended_keeps_the_finished_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(1)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                Ok(fake_output())
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == sequence && snap.finished);
        assert!(snap.finished, "1 秒的用例应该先自然播完");
        let finished_seq = snap.finished_seq;
        let opens_before = opens.load(Ordering::SeqCst);

        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        // 音频线程每 100ms 才看一眼错误槽：持续采样到 2 秒上限，
        // 慢机器只会让观察窗口变长，不会因为「这一拍还没轮到」变成假绿。
        // shortcut: 要精确证明 `_ if ended` 被执行，得给引擎换可控时钟；
        // 现在靠「窗口内这几条不变量一直不变」兜住。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let snap = engine.snapshot();
            assert!(
                snap.error.is_empty(),
                "播完之后设备失效不该报错停机：{}",
                snap.error
            );
            assert!(snap.finished, "仍然是播完状态，UI 才能切下一首");
            assert_eq!(
                snap.finished_seq, finished_seq,
                "不能重复上报播完，否则 UI 会连跳两首"
            );
            assert_eq!(
                opens.load(Ordering::SeqCst),
                opens_before,
                "播完了没有可接的位置，不该再开输出"
            );
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// 重试用尽才落回旧行为：报错停机，等用户手动播放。
    #[test]
    fn device_loss_gives_up_after_bounded_reconnect_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = slots.clone();
        let counted = opens.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                if attempt == 0 {
                    return Ok(fake_output());
                }
                Err(rodio::DeviceSinkError::NoDevice)
            },
            || Some("wasapi:speakers".to_string()),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);
        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let snap = wait_for(&engine, |snap| !snap.error.is_empty());
        assert_eq!(snap.error, AUDIO_OUTPUT_LOST, "重试用尽要落回原来的提示");
        assert!(
            !snap.playing && !snap.finished,
            "报错后停住，等用户手动播放"
        );
        let opens = opens.load(Ordering::SeqCst);
        assert!(
            opens >= 2 && opens <= 1 + RECONNECT_ATTEMPTS as usize,
            "启动开一次 + 每个重试开一次：真试过重连，而且用完就停，实际 {opens}"
        );
    }

    /// 重连已经处理过这次设备变化：轮询不能在 2 秒后再把它算一遍、再停一次声音。
    #[test]
    fn reconnect_keeps_the_device_watcher_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let device: Arc<Mutex<Option<String>>> =
            Arc::new(Mutex::new(Some("wasapi:speakers".to_string())));
        let recorded = slots.clone();
        let counted = opens.clone();
        let probed = device.clone();
        let probed_count = probes.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                Ok(fake_output())
            },
            move || {
                probed_count.fetch_add(1, Ordering::SeqCst);
                probed.lock().unwrap().clone()
            },
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);

        // 默认设备先换好，再让旧流失效——这正是拔耳机/切虚拟声卡的真实顺序。
        *device.lock().unwrap() = Some("wasapi:usb-headset".to_string());
        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let snap = engine.snapshot();
            if opens.load(Ordering::SeqCst) >= 2 && snap.playing && snap.error.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(opens.load(Ordering::SeqCst), 2, "重连本身只该开一次输出");

        // 等下一轮探测真的发生：基线没对齐的话这里会再重建一次。
        wait_for_next_probe(&engine, &probes, "重连后的设备轮询没有继续");
        assert_eq!(
            opens.load(Ordering::SeqCst),
            2,
            "重连已经处理过这次切换，轮询不能再来一遍"
        );
        assert!(engine.snapshot().playing, "多等这一会儿不该把歌停下");

        // 之后再真的换一次设备：跟随切换仍然只触发一次，声音不停。
        *device.lock().unwrap() = Some("wasapi:bluetooth".to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut followed = false;
        while std::time::Instant::now() < deadline {
            let snap = engine.snapshot();
            if opens.load(Ordering::SeqCst) >= 3 && snap.playing && snap.error.is_empty() {
                followed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(followed, "再换设备要跟着重建一次");
        // 等下一轮探测真的发生，确认不会连着重建第二遍。
        wait_for_next_probe(&engine, &probes, "跟随切换后的设备轮询没有继续");
        assert_eq!(opens.load(Ordering::SeqCst), 3, "跟随切换只该重建一次");
    }

    /// 设备切换开流失败：基线不能先提交，下一轮轮询要重试，成功后只重建一次。
    #[test]
    fn failed_device_follow_retries_on_the_next_poll() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let device: Arc<Mutex<Option<String>>> =
            Arc::new(Mutex::new(Some("wasapi:speakers".to_string())));
        let recorded = slots.clone();
        let counted = opens.clone();
        let probed = device.clone();
        let probed_count = probes.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                // 启动成功；第一次设备切换失败一次，下一轮再成功。
                if attempt == 1 {
                    return Err(rodio::DeviceSinkError::NoDevice);
                }
                Ok(fake_output())
            },
            move || {
                probed_count.fetch_add(1, Ordering::SeqCst);
                probed.lock().unwrap().clone()
            },
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);

        // 默认设备换成 USB：第一次跟随开流失败，下一轮必须再试。
        *device.lock().unwrap() = Some("wasapi:usb-headset".to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && opens.load(Ordering::SeqCst) < 3 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            opens.load(Ordering::SeqCst) >= 3,
            "第一次切换失败后没有在下一轮重试"
        );
        let snap = engine.snapshot();
        assert!(snap.error.is_empty(), "重试成功后不该报错：{}", snap.error);
        assert!(snap.playing, "重试成功后要接着播");

        // 成功后基线提交：等下一轮探测真的发生，确认它不会再白重建一次。
        wait_for_next_probe(&engine, &probes, "切换成功后设备轮询没有继续");
        assert_eq!(opens.load(Ordering::SeqCst), 3, "切换成功后不该再重建");
    }

    /// 重连成功但 probe 失败：基线用重连时选中的默认设备。
    ///
    /// 下一轮轮询之前默认设备又换成别的：基线不能置空，否则新默认会被直接采纳，
    /// 流留在重连打开的那台设备上。
    #[test]
    fn reconnect_without_a_probe_uses_the_selected_device_as_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(30)).unwrap();

        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let device: Arc<Mutex<Option<String>>> =
            Arc::new(Mutex::new(Some("wasapi:speakers".to_string())));
        let recorded = slots.clone();
        let counted = opens.clone();
        let probed = device.clone();
        let engine = PlaybackEngine::with_output(
            0.0,
            move |failures| {
                counted.fetch_add(1, Ordering::SeqCst);
                recorded.lock().unwrap().push(failures);
                // 重连时选中的是 usb；probe 当时拿不到默认设备。
                Ok(fake_output_with_id(Some("wasapi:usb-headset")))
            },
            move || probed.lock().unwrap().clone(),
        );

        let sequence = engine.load(
            TrackItem {
                id: "a".into(),
                duration_seconds: 30,
                ..Default::default()
            },
            cached_track(&path),
        );
        wait_for(&engine, |snap| snap.load_seq == sequence && snap.playing);

        // 拔设备那几秒 probe 拿不到默认设备；重连本身还是开出了新输出。
        *device.lock().unwrap() = None;
        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应该把错误槽交出来");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && opens.load(Ordering::SeqCst) < 2 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(opens.load(Ordering::SeqCst) >= 2, "重连没有发生");
        assert!(engine.snapshot().playing, "重连后要接着播");

        // 下一轮轮询之前默认设备又换成蓝牙：基线认的是 usb，才会跟到蓝牙；
        // 基线置空的话，蓝牙会被直接采纳，流留在 usb 上。
        *device.lock().unwrap() = Some("wasapi:bluetooth".to_string());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && opens.load(Ordering::SeqCst) < 3 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            opens.load(Ordering::SeqCst),
            3,
            "默认设备换到蓝牙后要跟随一次"
        );
    }

    #[test]
    fn engine_starts_without_audio_device_and_reports_state() {
        // 确定性模拟没有音频设备：不依赖 runner 恰好未安装声卡。
        let engine = PlaybackEngine::with_no_device(1.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while engine.snapshot().error.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let snap = engine.snapshot();
        assert_eq!(snap.volume, 1.0);
        assert!(!snap.playing);
        assert!(!snap.error.is_empty());
    }

    #[test]
    #[ignore = "requires a system audio device and wall-clock timing"]
    fn playback_position_tracks_wall_clock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, test_wav(8)).unwrap();
        let engine = PlaybackEngine::with_volume(1.0);
        let seq = engine.load(
            TrackItem {
                id: "clock".into(),
                duration_seconds: 8,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty(), "装载失败：{}", snap.error);
        // 等首个有效位置再计时，避免把 100ms 快照节拍算成漂移。
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.0);

        let started = std::time::Instant::now();
        let initial = snap.position_seconds;
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let elapsed = started.elapsed().as_secs_f64();
        let delta = engine.snapshot().position_seconds - initial;
        assert!(
            (delta - elapsed).abs() < 0.35,
            "播放位置增量应跟随墙钟，实际 wall={elapsed:.3}s delta={delta:.3}s"
        );
    }

    #[test]
    fn load_first_span_uses_decoder_channels_and_rate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.wav");
        std::fs::write(&path, test_wav_at(44_100, 2, 1)).unwrap();
        let (engine, sources) = engine_with_manual_output(44_100, 2);
        let seq = engine.load(
            TrackItem {
                id: "stereo".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path),
        );
        let snap = wait_for(&engine, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty(), "装载失败：{}", snap.error);
        let mut guard = sources.lock().unwrap();
        let mut source = guard.remove(0);
        drop(guard);
        let samples = drain_mixer_samples(&mut source, 256);
        assert_eq!(samples.len(), 512, "44.1k 立体声应产出 256 帧");
        assert!(
            (samples[0] - 0.5).abs() < 1e-3,
            "首帧左声道应是 +0.5：{}",
            samples[0]
        );
        assert!(
            (samples[1] + 0.5).abs() < 1e-3,
            "首帧右声道应是 -0.5：{}",
            samples[1]
        );
        for frame in 0..256 {
            let left = samples[frame * 2];
            let right = samples[frame * 2 + 1];
            assert!(
                (left + right).abs() < 1e-3,
                "第 {frame} 帧左右声道应反相：{left} / {right}"
            );
        }
    }

    #[test]
    fn eq_source_span_change_recomputes_in_audio_path() {
        let control = test_eq_control();
        control.set_eq(&eight_k_band());
        let span0 = vec![0.1f32; 800];
        let span1 = vec![0.1f32; 4_800 * 2];
        let source = SpanSource::new(vec![(1, 8_000, span0), (2, 48_000, span1)]);
        let mut wrapped = wrap_decoder(source, &control);
        assert_eq!(control.snapshot().decoder_sample_rate, 8_000);
        assert_eq!(
            control.snapshot().applied_preamp_db,
            0.0,
            "8k 下 8 kHz 段旁路，前级应为 0"
        );

        let output: Vec<f32> = wrapped.by_ref().collect();
        assert_eq!(output.len(), 800 + 4_800 * 2);
        assert_eq!(control.snapshot().decoder_sample_rate, 48_000);
        assert!(
            (control.snapshot().applied_preamp_db + 7.0).abs() < 1e-6,
            "48k 下 8 kHz 段生效，前级应重算为 -7 dB"
        );
    }

    #[test]
    fn load_applies_eq_and_bypass_passthrough() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 1)).unwrap();
        let (engine, sources) = engine_with_manual_output(48_000, 2);
        let mut source = load_tone_and_drain(&engine, &sources, &path, "tone", 1);
        let seq = engine.snapshot().load_seq;
        let bypass = drain_mixer_samples(&mut source, 4_800);
        let bypass_rms = rms(bypass.iter().copied());
        assert!(
            (bypass_rms - 0.353_553).abs() < 0.005,
            "旁路应直通 0.5 幅度 1kHz 余弦：rms={bypass_rms}"
        );
        assert_eq!(engine.eq_snapshot().applied_preamp_db, 0.0);
        assert_eq!(engine.eq_snapshot().decoder_sample_rate, 48_000);

        engine.set_eq(&single_band_1k());
        let _ = drain_mixer_samples(&mut source, 4_800);
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);
        let eq = drain_mixer_samples(&mut source, 4_800);
        let eq_rms = rms(eq.iter().copied());
        assert!(
            (eq_rms - 0.315_11).abs() < 0.01,
            "1k +6 dB 经自动前级 -7 dB 后净 -1 dB：rms={eq_rms}"
        );
        assert_eq!(engine.snapshot().load_seq, seq, "改 EQ 不该重新装载");
    }

    #[test]
    fn set_eq_realtime_changes_output_without_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 1)).unwrap();
        let (engine, sources) = engine_with_manual_output(48_000, 2);
        let mut source = load_tone_and_drain(&engine, &sources, &path, "tone", 1);
        let seq = engine.snapshot().load_seq;
        let before = rms(drain_mixer_samples(&mut source, 4_800));
        assert!((before - 0.353_553).abs() < 0.005, "初始旁路：rms={before}");

        engine.set_eq(&single_band_1k());
        let _ = drain_mixer_samples(&mut source, 4_800);
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);
        let boosted = rms(drain_mixer_samples(&mut source, 4_800));
        assert!(
            (boosted - 0.315_11).abs() < 0.01,
            "实时开 EQ 应生效：rms={boosted}"
        );
        let snap = engine.snapshot();
        assert_eq!(snap.load_seq, seq, "实时改 EQ 不该重新装载");
        assert!(snap.playing && snap.error.is_empty());

        engine.set_eq(&eq_settings(false, [0.0; 10]));
        let _ = drain_mixer_samples(&mut source, 4_800);
        assert_eq!(engine.eq_snapshot().applied_preamp_db, 0.0);
        let bypassed = rms(drain_mixer_samples(&mut source, 4_800));
        assert!(
            (bypassed - 0.353_553).abs() < 0.005,
            "实时关 EQ 应回到直通：rms={bypassed}"
        );
    }

    #[test]
    fn try_seek_clears_state_and_keeps_eq_active() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 2)).unwrap();
        let (engine, sources) = engine_with_manual_output(48_000, 2);
        engine.set_eq(&single_band_1k());
        let mut source = load_tone_and_drain(&engine, &sources, &path, "tone", 2);
        let before = rms(drain_mixer_samples(&mut source, 4_800));
        assert!(
            (before - 0.315_11).abs() < 0.01,
            "装载即应带 EQ：rms={before}"
        );
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);

        engine.seek(1.0);
        let snap = wait_for(&engine, |snap| {
            !snap.seek_pending && snap.position_seconds >= 0.99
        });
        assert!(snap.error.is_empty(), "seek 失败：{}", snap.error);
        assert!(snap.playing);
        // 旧播放器停掉前可能还会漏出几帧，先冲掉再量新源。
        let _ = drain_mixer_samples(&mut source, 4_800);
        let after = rms(drain_mixer_samples(&mut source, 4_800));
        assert!(
            (after - 0.315_11).abs() < 0.01,
            "seek 后 EQ 仍应生效：rms={after}"
        );
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);
        assert_eq!(engine.eq_snapshot().decoder_sample_rate, 48_000);
    }

    #[test]
    fn reconfigure_audio_keeps_eq_params() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 1)).unwrap();
        let (engine, sources) = engine_with_manual_output(48_000, 2);
        engine.set_eq(&single_band_1k());
        let _first = load_tone_and_drain(&engine, &sources, &path, "tone", 1);
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);

        engine.reconfigure_audio();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && sources.lock().unwrap().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let mut guard = sources.lock().unwrap();
        assert!(!guard.is_empty(), "重配后应打开新输出");
        let mut second = guard.remove(0);
        drop(guard);
        // 新 mixer 先发布、播放器后接上；用一条音量回执确认重配命令已处理完，
        // 再恢复测量音量，避免在空 mixer 上量到静音。
        let current_volume = engine.snapshot().volume;
        ack_volume_after_command(&engine, "重配后的音量回执没有回来");
        engine.set_volume(current_volume);
        let snap = wait_for(&engine, |snap| (snap.volume - current_volume).abs() < 0.001);
        assert!(
            (snap.volume - current_volume).abs() < 0.001,
            "恢复音量回执没有回来"
        );
        let _ = drain_mixer_samples(&mut second, 4_800);
        let after = rms(drain_mixer_samples(&mut second, 4_800));
        assert!(
            (after - 0.315_11).abs() < 0.01,
            "重配后 EQ 仍应生效：rms={after}"
        );
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);
        assert_eq!(engine.eq_snapshot().decoder_sample_rate, 48_000);
        let snap = engine.snapshot();
        assert!(snap.error.is_empty(), "重配失败：{}", snap.error);
        assert!(snap.playing);
    }

    #[test]
    fn device_loss_reconnect_preserves_eq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 5)).unwrap();
        let sources: Arc<Mutex<Vec<rodio::mixer::MixerSource>>> = Arc::new(Mutex::new(Vec::new()));
        let slots: Arc<Mutex<Vec<OutputErrors>>> = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sources_for_open = sources.clone();
        let slots_for_open = slots.clone();
        let opens_for_open = opens.clone();
        let engine = PlaybackEngine::with_output(
            1.0,
            move |failures| {
                opens_for_open.fetch_add(1, Ordering::SeqCst);
                slots_for_open.lock().unwrap().push(failures);
                let channels = rodio::ChannelCount::new(2).expect("channels");
                let rate = rodio::SampleRate::new(48_000).expect("rate");
                let (mixer, source) = rodio::mixer::mixer(channels, rate);
                sources_for_open.lock().unwrap().push(source);
                Ok(AudioOutput::detached_with_id(mixer, None))
            },
            || Some("wasapi:speakers".to_string()),
        );
        engine.set_volume(1.0);
        engine.set_eq(&single_band_1k());
        let _first = load_tone_and_drain(&engine, &sources, &path, "tone", 5);
        let snap = wait_for(&engine, |snap| snap.position_seconds > 0.05);
        assert!(
            snap.position_seconds > 0.05,
            "进度没走：{}",
            snap.position_seconds
        );
        let first = slots
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("首个输出应有错误槽");
        *first.lock().unwrap() = Some(StreamFailure::DeviceLost);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut resumed = false;
        while std::time::Instant::now() < deadline {
            let snap = engine.snapshot();
            if opens.load(Ordering::SeqCst) >= 2
                && snap.playing
                && !snap.recovering
                && snap.error.is_empty()
            {
                resumed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(resumed, "设备失效后应自动重连");
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);
        assert_eq!(engine.eq_snapshot().decoder_sample_rate, 48_000);
        let mut guard = sources.lock().unwrap();
        assert!(!guard.is_empty(), "重连应打开新输出");
        let mut second = guard.remove(0);
        drop(guard);
        let _ = drain_mixer_samples(&mut second, 4_800);
        let after = rms(drain_mixer_samples(&mut second, 4_800));
        assert!(
            (after - 0.315_11).abs() < 0.01,
            "重连后 EQ 仍应生效：rms={after}"
        );
    }

    #[test]
    fn eq_snapshot_uses_decoder_rate_and_low_rate_bypass() {
        let dir = tempfile::tempdir().unwrap();
        let eight_band = eight_k_band();

        // 8k：8 kHz 频段 f0 >= 0.45·fs，整段旁路，前级 0。
        let path8 = dir.path().join("8k.wav");
        std::fs::write(&path8, test_wav_at(8_000, 2, 1)).unwrap();
        let (engine8, sources8) = engine_with_manual_output(8_000, 2);
        engine8.set_eq(&eight_band);
        let seq = engine8.load(
            TrackItem {
                id: "8k".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path8),
        );
        let snap = wait_for(&engine8, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty(), "8k 装载失败：{}", snap.error);
        assert_eq!(engine8.eq_snapshot().decoder_sample_rate, 8_000);
        assert_eq!(engine8.eq_snapshot().applied_preamp_db, 0.0);
        let mut guard = sources8.lock().unwrap();
        let mut source8 = guard.remove(0);
        drop(guard);
        let rms8 = rms(drain_mixer_samples(&mut source8, 4_800));
        assert!(
            (rms8 - 0.353_553).abs() < 0.005,
            "8k 旁路应直通：rms={rms8}"
        );

        // 16k：8 kHz 仍 >= 0.45·fs，旁路。
        let path16 = dir.path().join("16k.wav");
        std::fs::write(&path16, test_wav_at(16_000, 2, 1)).unwrap();
        let (engine16, sources16) = engine_with_manual_output(16_000, 2);
        engine16.set_eq(&eight_band);
        let seq = engine16.load(
            TrackItem {
                id: "16k".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path16),
        );
        let snap = wait_for(&engine16, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty(), "16k 装载失败：{}", snap.error);
        assert_eq!(engine16.eq_snapshot().decoder_sample_rate, 16_000);
        assert_eq!(engine16.eq_snapshot().applied_preamp_db, 0.0);
        let mut guard = sources16.lock().unwrap();
        let mut source16 = guard.remove(0);
        drop(guard);
        let rms16 = rms(drain_mixer_samples(&mut source16, 4_800));
        assert!(
            (rms16 - 0.353_553).abs() < 0.005,
            "16k 旁路应直通：rms={rms16}"
        );

        // 44.1k 解码器 + 48k 输出：回读按 decoder 采样率，8 kHz 频段生效。
        let path44 = dir.path().join("44k.wav");
        std::fs::write(&path44, test_wav_at(44_100, 2, 1)).unwrap();
        let (engine44, _sources44) = engine_with_manual_output(48_000, 2);
        engine44.set_eq(&eight_band);
        let seq = engine44.load(
            TrackItem {
                id: "44k".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path44),
        );
        let snap = wait_for(&engine44, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty(), "44.1k 装载失败：{}", snap.error);
        assert_eq!(engine44.eq_snapshot().decoder_sample_rate, 44_100);
        assert_eq!(engine44.eq_snapshot().applied_preamp_db, -7.0);

        // 低采样率下 Treble 预设只让 1k/2k 生效：8k -3.1 dB，16k -4.7 dB。
        let treble = EqSettings {
            enabled: true,
            preset: "treble_boost".to_string(),
            bands: crate::eq::builtin_preset("treble_boost").unwrap().bands,
            ..Default::default()
        };
        let path8b = dir.path().join("8k-treble.wav");
        std::fs::write(&path8b, test_wav_at(8_000, 2, 1)).unwrap();
        let (engine8b, _sources8b) = engine_with_manual_output(8_000, 2);
        engine8b.set_eq(&treble);
        let seq = engine8b.load(
            TrackItem {
                id: "8k-treble".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path8b),
        );
        let snap = wait_for(&engine8b, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty());
        assert_eq!(engine8b.eq_snapshot().applied_preamp_db, -3.1);

        let path16b = dir.path().join("16k-treble.wav");
        std::fs::write(&path16b, test_wav_at(16_000, 2, 1)).unwrap();
        let (engine16b, _sources16b) = engine_with_manual_output(16_000, 2);
        engine16b.set_eq(&treble);
        let seq = engine16b.load(
            TrackItem {
                id: "16k-treble".into(),
                duration_seconds: 1,
                ..Default::default()
            },
            cached_track(&path16b),
        );
        let snap = wait_for(&engine16b, |snap| snap.load_seq == seq && snap.playing);
        assert!(snap.error.is_empty());
        assert_eq!(engine16b.eq_snapshot().applied_preamp_db, -4.7);
    }

    #[test]
    fn eq_control_is_not_part_of_playback_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 1)).unwrap();
        let (engine, sources) = engine_with_manual_output(48_000, 2);
        let mut source = load_tone_and_drain(&engine, &sources, &path, "tone", 1);
        let before = engine.snapshot();
        let settings = EqSettings {
            enabled: true,
            preset: "rock".to_string(),
            bands: crate::eq::BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]),
            custom_presets: Vec::new(),
            next_custom_id: 7,
        };
        engine.set_eq(&settings);
        let after = engine.snapshot();
        assert_eq!(before, after, "set_eq 不该改 PlaybackSnapshot");
        let _ = drain_mixer_samples(&mut source, 4_800);
        assert_eq!(
            engine.eq_snapshot().applied_preamp_db,
            -7.0,
            "只认 enabled+bands，不认 preset"
        );
    }

    #[test]
    fn stop_and_forget_keeps_eq_control() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        std::fs::write(&path, test_wav_at(48_000, 2, 1)).unwrap();
        let (engine, sources, opens) = engine_with_manual_output_counted(48_000, 2);
        engine.set_eq(&single_band_1k());
        let mut source = load_tone_and_drain(&engine, &sources, &path, "tone", 1);
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);

        engine.stop_and_forget();
        let snap = wait_for(&engine, |snap| snap.track_id.is_empty() && !snap.playing);
        assert!(snap.track_id.is_empty());
        assert_eq!(
            engine.eq_snapshot().applied_preamp_db,
            -7.0,
            "停止不该清 EQ 参数"
        );
        assert_eq!(
            engine.eq_snapshot().decoder_sample_rate,
            0,
            "停止后 decoder 采样率应清零"
        );

        let _ = load_tone(&engine, &path, "tone-2", 1);
        assert_eq!(opens.load(Ordering::SeqCst), 1, "停止再装载复用同一个输出");
        let _ = drain_mixer_samples(&mut source, 4_800);
        let after = rms(drain_mixer_samples(&mut source, 4_800));
        assert!(
            (after - 0.315_11).abs() < 0.01,
            "重新装载后 EQ 仍应生效：rms={after}"
        );
        assert_eq!(engine.eq_snapshot().decoder_sample_rate, 48_000);
    }

    #[test]
    fn fail_playback_clears_decoder_rate() {
        let control = test_eq_control();
        let source = EqSource::new(
            SpanSource::new(vec![(1, 48_000, vec![0.0f32; 64])]),
            control.clone(),
        );
        assert_eq!(control.snapshot().decoder_sample_rate, 48_000);
        let mut player = None;
        let mut output = None;
        let mut lease = None;
        let mut current_path = None;
        let state = Arc::new(Mutex::new(PlaybackSnapshot::default()));
        fail_playback(
            &mut player,
            &mut output,
            &mut lease,
            &mut current_path,
            &state,
            control.as_ref(),
            "测试停机".to_string(),
        );
        assert_eq!(control.snapshot().decoder_sample_rate, 0);
        assert_eq!(state.lock().unwrap().error, "测试停机");
        drop(source);
    }

    #[test]
    fn load_next_track_keeps_eq_params() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.wav");
        let path_b = dir.path().join("b.wav");
        std::fs::write(&path_a, test_wav_at(48_000, 2, 1)).unwrap();
        std::fs::write(&path_b, test_wav_at(48_000, 2, 1)).unwrap();
        let (engine, sources, opens) = engine_with_manual_output_counted(48_000, 2);
        engine.set_eq(&single_band_1k());
        let mut source = load_tone_and_drain(&engine, &sources, &path_a, "a", 1);
        let snap = load_tone(&engine, &path_b, "b", 1);
        assert_eq!(snap.track_id, "b");
        assert_eq!(opens.load(Ordering::SeqCst), 1, "切歌复用同一个输出");
        let _ = drain_mixer_samples(&mut source, 4_800);
        let after = rms(drain_mixer_samples(&mut source, 4_800));
        assert!(
            (after - 0.315_11).abs() < 0.01,
            "切歌后 EQ 仍应生效：rms={after}"
        );
        assert_eq!(engine.eq_snapshot().applied_preamp_db, -7.0);
        assert_eq!(engine.eq_snapshot().decoder_sample_rate, 48_000);
    }

    #[test]
    fn cache_usage_classifies_bytes_files_and_songs() {
        let dir = std::env::temp_dir().join(format!("sodam-cache-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("original")).expect("mkdir");
        std::fs::write(dir.join("a.m4a"), [0u8; 100]).expect("m4a");
        std::fs::write(dir.join("a.quality"), b"lossless\t100").expect("sidecar");
        std::fs::write(dir.join("b.part"), [0u8; 50]).expect("part");
        std::fs::write(dir.join("original/full.img"), [0u8; 25]).expect("cover");

        let usage = crate::cache::CacheUsage::scan(&dir);
        // 字节：递归含子目录，全部文件都算（100 + 12 + 50 + 25）
        assert_eq!(usage.bytes, 187, "应含子目录与边车/part");
        assert_eq!(usage.files, 4);
        // 歌曲数：只数顶层 .m4a（边车/part 不算歌）
        assert_eq!(usage.songs, 1);
        assert!(!usage.incomplete);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
