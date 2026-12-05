//! 播放引擎：用 rodio 播放 libresoda 解密后的本地文件。
//!
//! 设计：`OutputStream` 在 rodio 0.20 里是 `!Send`，所以**音频对象全部留在专属线程**，
//! UI 侧只通过命令通道操作、通过 `Arc<Mutex<PlaybackSnapshot>>` 读状态。
//!
//! 没有可用音频设备时**不 panic**：把错误写进快照，界面照常能跑（用户可能没接耳机）。
//!
//! **跟随系统默认输出设备**：Windows(WASAPI)、macOS(CoreAudio) 下流在创建时就跟设备
//! 绑死，切换默认设备（音响 → USB 耳机）对已开的流无效，必须重建；否则要重启应用才生效。
//! 播放线程每 2 秒探测一次默认设备 ID，变化时换新输出并从原位置续播。
//! Linux 的 cpal ALSA 后端恒返回 `default` 单一设备，且 PipeWire/WirePlumber 会把现有流
//! 自动迁到新的默认节点，因此探测天然不触发 —— 行为与修复前一致。

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use crate::log_outlet::{log_event, LogLevel, LogTopic};
use crate::models::TrackItem;
use crate::session::CachedTrack;
use std::sync::atomic::{AtomicU64, Ordering};

// 错误文案约定：描述「用户现在能做什么」，不复述驱动/解码器原文；
// 技术原文一律进日志。文案不许承诺引擎没在做的事——「正在重新获取」就不实：
// 本地文件失效之后没有任何自动重取，要用户按下播放才会重新取流。
const TRACK_FILE_UNREADABLE: &str = "这首歌的文件读不出来，请重新播放。";
const AUDIO_DEVICE_UNAVAILABLE: &str = "音频设备不可用，请重新播放。";
/// 音频线程已退出时的兜底文案。改它要同时改 `crates/sodam/src/ui/i18n.rs` 的
/// `english_text` 和 `engine_error`，两处都没测试守着；结尾不带句号。
const AUDIO_THREAD_GONE: &str = "音频线程已退出，请重启应用";

/// 播放器状态快照（UI 每帧读这个，加锁时间极短）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaybackSnapshot {
    pub track_id: String,
    pub title: String,
    pub playing: bool,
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
    /// 错误序号：每次写入错误 +1，暂停时也能让心跳发现新错误。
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

type OutputErrors = Arc<Mutex<Option<String>>>;

/// 音频输出句柄：系统流由 `_sink` 保活，只留 `Mixer` 会让声音立刻停掉。
///
/// 包一层是为了测试：没有声卡的 CI 也能塞一个「只有 mixer、没有系统流」的输出，
/// 把装载成功这条路径跑到。
struct AudioOutput {
    mixer: rodio::mixer::Mixer,
    _sink: Option<rodio::MixerDeviceSink>,
}

impl AudioOutput {
    fn from_sink(sink: rodio::MixerDeviceSink) -> Self {
        Self {
            mixer: sink.mixer().clone(),
            _sink: Some(sink),
        }
    }

    #[cfg(test)]
    fn detached(mixer: rodio::mixer::Mixer) -> Self {
        Self { mixer, _sink: None }
    }

    fn mixer(&self) -> &rodio::mixer::Mixer {
        &self.mixer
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
    /// 跳转到指定秒数
    Seek {
        seconds: f64,
        track_id: String,
    },
}

/// 播放引擎句柄（可以在任意线程调用，内部只有发命令与读快照）。
pub struct PlaybackEngine {
    tx: Sender<Command>,
    snapshot: Arc<Mutex<PlaybackSnapshot>>,
    next_load: AtomicU64,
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
        let spawned = std::thread::Builder::new()
            .name("sodam-audio".to_string())
            .spawn(move || audio_thread(rx, state, open_output, probe));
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

    /// 跳转到指定秒数（越界会被引擎裁剪到 [0, 时长]）。
    pub fn seek(&self, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }
        // 在发命令前同步失效完成事件。音频线程最多要等 100ms 才取到命令，
        // UI 心跳可能先看到旧曲目的 finished=true，因此不能只在音频线程里清。
        let track_id = match self.snapshot.lock() {
            Ok(mut snap) if !snap.track_id.is_empty() => {
                snap.seek_seq = snap.seek_seq.wrapping_add(1);
                snap.seek_pending = true;
                snap.finished = false;
                snap.position_seconds = seconds.max(0.0);
                snap.track_id.clone()
            }
            _ => return,
        };
        self.send(Command::Seek {
            seconds: seconds.max(0.0),
            track_id,
        });
    }
}

fn record_error(snap: &mut PlaybackSnapshot, message: String) {
    snap.error = message;
    snap.error_seq = snap.error_seq.wrapping_add(1);
    snap.playing = false;
    snap.finished = false;
}

fn clear_error(snap: &mut PlaybackSnapshot) {
    snap.error.clear();
}

fn set_error(state: &Arc<Mutex<PlaybackSnapshot>>, message: String) {
    if let Ok(mut snap) = state.lock() {
        record_error(&mut snap, message);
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
    snap.position_seconds = 0.0;
}

/// 停止播放态、清掉曲目身份/时长和错误文案（进度由 `stop_playback_state` 归零）。
///
/// UI 线程（`stop_and_forget`）和音频线程（`Stop { forget: true }`）共用的同一份。
fn clear_playback_state(snap: &mut PlaybackSnapshot) {
    stop_playback_state(snap);
    forget_current_track(snap);
    snap.error.clear();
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

fn sync_progress(state: &Arc<Mutex<PlaybackSnapshot>>, player: &rodio::Player) {
    // 不拿快照锁调用 rodio，避免设备/解码器锁等待传染到 UI 的 snapshot()。
    let position = player.get_pos().as_secs_f64();
    let playing = !player.is_paused() && !player.empty();
    if let Ok(mut snap) = state.lock() {
        snap.position_seconds = position;
        snap.playing = playing;
    }
}

fn should_report_completion(empty: bool, finished_reported: bool, seek_pending: bool) -> bool {
    empty && !finished_reported && !seek_pending
}

fn mark_seek_succeeded(state: &Arc<Mutex<PlaybackSnapshot>>, seconds: f64, playing: bool) {
    if let Ok(mut snap) = state.lock() {
        snap.seek_pending = false;
        snap.finished = false;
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
    let (player, source) = rodio::Player::new();
    player.set_volume(volume);
    player.append(decoder);
    // 先暂停再挂到 mixer，避免 seek 完成前往旧起点漏出几毫秒声音。
    player.pause();
    mixer.add(source);
    if position > std::time::Duration::ZERO && player.try_seek(position).is_err() {
        return Err("音频源不支持后退/跳转".to_string());
    }
    if !paused {
        player.play();
    }
    Ok(player)
}

/// 处理 cpal 的流错误。
///
/// 缓冲区欠载（ALSA XRUN / EPIPE）是偶发抖动，cpal 自己会 `try_recover` 接着播，
/// 所以只记日志；其余错误才算输出失效，写进 `errors` 让播放线程拆掉输出。
/// 返回写出的日志事件名，测试据此区分两条路径。
fn record_stream_error(err: &rodio::cpal::StreamError, errors: &OutputErrors) -> &'static str {
    let detail = err.to_string();
    let recoverable = matches!(err, rodio::cpal::StreamError::BufferUnderrun);
    let event = if recoverable {
        "underrun"
    } else {
        "device_lost"
    };
    log_event(
        LogLevel::Warn,
        LogTopic::Audio,
        event,
        &[("detail", detail.as_str())],
    );
    if recoverable {
        return event;
    }
    if let Ok(mut slot) = errors.lock() {
        *slot = Some("音频输出中断了。".to_string());
    }
    event
}

fn open_output(errors: OutputErrors) -> OutputResult {
    rodio::DeviceSinkBuilder::from_default_device()?
        .with_error_callback(move |err| {
            record_stream_error(&err, &errors);
        })
        .open_sink_or_fallback()
        .map(AudioOutput::from_sink)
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
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    let host = rodio::cpal::default_host();
    let device = host.default_output_device()?;
    device.id().ok().map(|id| id.to_string())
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

    /// 每个 tick 调用一次；返回 `true` 表示默认设备确实换了。
    fn poll(&mut self, probe: &mut impl FnMut() -> Option<String>) -> bool {
        self.ticks = self.ticks.saturating_add(1);
        if self.ticks < DEVICE_POLL_TICKS {
            return false;
        }
        self.ticks = 0;
        let Some(current) = probe() else {
            return false;
        };
        let changed = match &self.last {
            Some(previous) => *previous != current,
            None => false,
        };
        self.last = Some(current);
        changed
    }
}

fn audio_thread(
    rx: Receiver<Command>,
    state: Arc<Mutex<PlaybackSnapshot>>,
    mut open_output: impl FnMut(OutputErrors) -> OutputResult,
    mut probe: impl FnMut() -> Option<String>,
) {
    let stream_error = Arc::new(Mutex::new(None));
    // 失效的输出会在下一次装载时重新打开，不把启动时/休眠后的失败永久锁死。
    let mut output = match open_output(stream_error.clone()) {
        Ok(device) => Some(device),
        Err(err) => {
            log_engine_failure("音频设备不可用", &err);
            set_error(&state, "找不到可用的音频设备。".to_string());
            None
        }
    };

    let mut player: Option<rodio::Player> = None;
    // 重建输出时要从原位置续播，必须记住当前曲目的文件路径。
    let mut current_path: Option<PathBuf> = None;
    let mut device_watcher = DeviceWatcher::new(probe());
    let mut _current_lease = None;
    let mut watchdog = OutputWatchdog::new(std::time::Instant::now());
    // 当前曲目是否已经上报过「播完」；换曲时重置
    let mut finished_reported = false;
    loop {
        let stream_failure = stream_error.lock().ok().and_then(|mut error| error.take());
        if let Some(error) = stream_failure {
            if let Some(previous) = player.take() {
                previous.stop();
            }
            _current_lease = None;
            current_path = None;
            output = None;
            set_error(&state, error);
            finished_reported = true;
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
                    if let Some(previous) = player.take() {
                        previous.stop();
                    }
                    _current_lease = None;
                    current_path = None;
                    output = None;
                    set_error(&state, "音频输出长时间无响应，请重试播放".to_string());
                    finished_reported = true;
                    continue;
                }
                sync_progress(&state, current);
                // 播完：置 finished，UI 会据此自动切下一首
                // 注意：sync_progress 会把 playing 置 false，所以这里不能用 playing 判断，
                // 必须用本地的 finished_reported 标志（否则自动下一首永远不触发）。
                let seek_pending = state.lock().map(|snap| snap.seek_pending).unwrap_or(false);
                if should_report_completion(current.empty(), finished_reported, seek_pending) {
                    finished_reported = true;
                    if let Ok(mut snap) = state.lock() {
                        snap.playing = false;
                        snap.finished = true;
                        snap.finished_seq = snap.finished_seq.wrapping_add(1);
                    }
                }
            }
            // 设备切换放在「播完」判定**之后**：如果恰好在这个 tick 播完，
            // 必须先上报 finished（UI 才会切下一首），否则重建输出会把空播放器
            // 丢掉，finished 永远不触发，播放会卡在上一首的结尾。
            // 系统默认输出设备被切换（Windows 音响 → USB 耳机、macOS 换 AirPods…）：
            // 已打开的流仍绑在旧设备上，不重建就得重启应用才生效。
            if output.is_some() && device_watcher.poll(&mut probe) {
                follow_default_output(
                    &mut output,
                    &mut player,
                    &mut current_path,
                    &mut watchdog,
                    &state,
                    &stream_error,
                    &mut open_output,
                );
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
                if let Some(previous) = player.take() {
                    previous.stop();
                }
                _current_lease = None;
                // 换了曲目就先断掉旧路径：装载失败时播放器已经没了，
                // 但这条路径还指着上一首，拖进度条会拿它重建播放器。
                current_path = None;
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
                let new_player = rodio::Player::connect_new(device.mixer());
                let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                new_player.set_volume(volume);
                new_player.append(decoder);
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
                    clear_error(&mut snap);
                    snap.finished = false;
                    snap.seek_pending = false;
                    finished_reported = false;
                }
                player = Some(new_player);
                current_path = Some(path);
                watchdog = OutputWatchdog::new(std::time::Instant::now());
                _current_lease = Some(lease);
            }
            Command::Toggle => {
                if let Some(current) = &player {
                    if current.is_paused() {
                        current.play();
                    } else {
                        current.pause();
                    }
                    sync_progress(&state, current);
                } else {
                    set_error(&state, "还没有可播放的曲目".to_string());
                }
            }
            Command::Play => {
                if let Some(current) = &player {
                    current.play();
                    sync_progress(&state, current);
                }
            }
            Command::Pause => {
                if let Some(current) = &player {
                    current.pause();
                    sync_progress(&state, current);
                }
            }
            Command::Stop { forget } => {
                if let Some(current) = player.take() {
                    current.stop();
                }
                _current_lease = None;
                current_path = None;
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
            Command::Seek { seconds, track_id } => {
                let current_track = state
                    .lock()
                    .map(|snap| snap.track_id.clone())
                    .unwrap_or_default();
                // 排队期间已切到别的曲目：这次 seek 已经过期。
                if current_track != track_id {
                    continue;
                }

                let target = std::time::Duration::from_secs_f64(seconds);
                let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                let paused = player.as_ref().is_some_and(rodio::Player::is_paused);
                let in_place = player
                    .as_ref()
                    .filter(|current| !current.empty())
                    .is_some_and(|current| current.try_seek(target).is_ok() && !current.empty());
                if in_place {
                    mark_seek_succeeded(&state, seconds, !paused);
                    finished_reported = false;
                    watchdog = OutputWatchdog::new(std::time::Instant::now());
                    continue;
                }

                if let Some(previous) = player.take() {
                    previous.stop();
                }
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
                match rebuild_player_at(device.mixer(), &path, target, volume, paused) {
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
        }
        if let Some(current) = &player {
            sync_progress(&state, current);
        }
    }
}

/// 默认设备变化后把输出重建到新设备，并从原位置继续播放。
///
/// 打开新设备失败时**保留旧流**（例如目标设备刚好在枚举瞬间消失），
/// 下一次轮询再试，避免一次瞬时失败把正在播的歌停掉。
fn follow_default_output(
    output: &mut Option<AudioOutput>,
    player: &mut Option<rodio::Player>,
    current_path: &mut Option<PathBuf>,
    watchdog: &mut OutputWatchdog,
    state: &Arc<Mutex<PlaybackSnapshot>>,
    stream_error: &Arc<Mutex<Option<String>>>,
    open_output: &mut impl FnMut(OutputErrors) -> OutputResult,
) {
    // 先把续播信息取出来，再去动旧流。
    let resume = player
        .as_ref()
        .filter(|current| !current.empty())
        .map(|current| (current.get_pos(), current.is_paused()));
    let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);

    let Ok(new_output) = open_output(stream_error.clone()) else {
        return;
    };
    if let Some(previous) = player.take() {
        previous.stop();
    }
    *output = Some(new_output);

    let Some((position, paused)) = resume else {
        // 没在播（已停止 / 已播完）：换好输出即可，下一次装载直接用新设备。
        *current_path = None;
        return;
    };
    let Some(path) = current_path.clone() else {
        return;
    };

    let Some(device) = output.as_ref() else {
        return;
    };
    let new_player = match rebuild_player_at(device.mixer(), &path, position, volume, paused) {
        Ok(player) => player,
        Err(err) => {
            log_engine_failure("切换音频设备后重新打开失败", &err);
            set_error(state, "切换音频设备后没能继续播放。".to_string());
            return;
        }
    };
    *player = Some(new_player);
    *watchdog = OutputWatchdog::new(std::time::Instant::now());
    if let Ok(mut snap) = state.lock() {
        snap.position_seconds = position.as_secs_f64();
        snap.playing = !paused;
        clear_error(&mut snap);
    }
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
    ) -> Vec<bool> {
        (0..DEVICE_POLL_TICKS)
            .map(|_| watcher.poll(probe))
            .collect()
    }

    #[test]
    fn pending_seek_suppresses_completion_until_it_finishes() {
        // 音频线程还没取到 Seek 时，旧的空 Player 不能再次上报完成；
        // 否则 UI 会消费新事件并自动下一首，正是 issue #50 的复现路径。
        assert!(!should_report_completion(true, false, true));
        assert!(should_report_completion(true, false, false));
        assert!(!should_report_completion(true, true, false));
        assert!(!should_report_completion(false, false, false));
    }

    #[test]
    fn seek_immediately_invalidates_finished_before_audio_thread_runs() {
        let (tx, rx) = channel();
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot {
                track_id: "track".into(),
                finished: true,
                finished_seq: 4,
                position_seconds: 120.0,
                ..Default::default()
            })),
            next_load: AtomicU64::new(1),
        };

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
            .all(|changed| !changed));

        // 切到 USB 耳机：只在真正探测的那一个 tick 报一次。
        *device.borrow_mut() = Some("wasapi:usb-headset".to_string());
        let ticks = advance(&mut watcher, &mut probe);
        assert_eq!(ticks.iter().filter(|changed| **changed).count(), 1);
        assert!(ticks.last().copied().unwrap_or(false));

        // 之后不再重复报（否则会持续重建输出）。
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));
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
            .all(|changed| !changed));

        // 探测失败（一瞬间拿不到默认设备）不能把正在播的歌打断。
        *device.borrow_mut() = None;
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));

        // 设备回来且没变：不报切换。
        *device.borrow_mut() = Some("coreaudio:builtin".to_string());
        assert!(advance(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));

        // 真正换成 AirPods 才报。
        *device.borrow_mut() = Some("coreaudio:airpods".to_string());
        assert_eq!(
            advance(&mut watcher, &mut probe)
                .iter()
                .filter(|changed| **changed)
                .count(),
            1
        );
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

    /// 没有声卡的 CI 也能把「装载成功」跑到：只挂一个 mixer，没有系统流。
    ///
    /// 拉样本的线程按 8kHz 实时节奏走，否则整段音频会在一瞬间被「播完」。
    fn fake_output() -> AudioOutput {
        let channels = rodio::ChannelCount::new(2).expect("2 channels");
        let rate = rodio::SampleRate::new(8_000).expect("8kHz");
        let (mixer, mut source) = rodio::mixer::mixer(channels, rate);
        std::thread::spawn(move || loop {
            // 320 samples @ 8kHz 立体声 = 20ms。
            for _ in 0..320 {
                if source.next().is_none() {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        });
        AudioOutput::detached(mixer)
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

    #[test]
    fn disconnected_worker_acknowledges_loads_and_releases_their_leases() {
        let (tx, rx) = channel();
        drop(rx);
        let engine = PlaybackEngine {
            tx,
            snapshot: Arc::new(Mutex::new(PlaybackSnapshot::default())),
            next_load: AtomicU64::new(1),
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
    fn buffer_underrun_does_not_stop_playback_but_device_loss_does() {
        // 回归：ALSA 欠载只是一次抖动，cpal 会 try_recover 接着播；
        // 写成致命错误会让界面停在「音频输出中断了。」（蓝牙 A2DP 下实测踩过）。
        let errors: OutputErrors = Arc::new(Mutex::new(None));
        assert_eq!(
            record_stream_error(&rodio::cpal::StreamError::BufferUnderrun, &errors),
            "underrun"
        );
        assert!(
            errors.lock().unwrap().is_none(),
            "欠载不能写致命错误，否则整首会停住"
        );

        // 设备真的没了，仍然要停机报错。
        assert_eq!(
            record_stream_error(&rodio::cpal::StreamError::DeviceNotAvailable, &errors),
            "device_lost"
        );
        assert_eq!(
            errors.lock().unwrap().as_deref(),
            Some("音频输出中断了。"),
            "设备丢失必须写致命错误"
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
