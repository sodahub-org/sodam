//! Linux 原生 PipeWire 输出后端。
//!
//! 只替换 rodio 的“PCM 输出到设备”层：解码、seek、音量、暂停仍由 rodio
//! `Mixer` / `Player` 完成。`MixerSource` 产出的 f32 样本由 PipeWire 的
//! process 回调写入 F32LE 流；PipeWire 自己把流接到默认 sink。

use std::{
    io::Cursor,
    num::NonZero,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Condvar, Mutex, Once,
    },
    time::{Duration, Instant},
};

use pipewire as pw;
use pw::{properties::properties, spa};
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{serialize::PodSerializer, Pod, Property, Value as PodValue},
    sys as spa_sys,
    utils::Direction,
};

use crate::{
    audio::{AudioOutput, OutputErrors, StreamFailure},
    audio_config,
    log_outlet::{log_event, LogLevel, LogTopic},
};

const CHANNELS: u32 = 2;
const SAMPLE_BYTES: usize = std::mem::size_of::<f32>();
const STRIDE: usize = SAMPLE_BYTES * CHANNELS as usize;
const INIT_TIMEOUT: Duration = Duration::from_secs(5);

/// PipeWire 的 `delay` 单位是 ticks，rate = num/denom（通常 1/sample_rate）。
fn latency_ns_from_ticks(delay_ticks: i64, rate_num: u32, rate_denom: u32) -> i64 {
    if rate_denom == 0 {
        return 0;
    }
    let seconds = delay_ticks as f64 * rate_num as f64 / rate_denom as f64;
    (seconds * 1_000_000_000.0).max(0.0) as i64
}

/// 按采样率算 20ms 的 buffer 字节数。
fn buffer_bytes_for_rate(rate: u32) -> i32 {
    ((rate as usize / 50) * STRIDE) as i32
}

static PW_INIT: Once = Once::new();
static UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// 最近一次 PipeWire 开流是否失败：默认后续重连直接走 ALSA；
/// 显式选择 PipeWire（设置页或 `SODAM_AUDIO_BACKEND=pipewire`）会绕过该标记，
/// 下次开流成功会清除它。
pub fn unavailable() -> bool {
    UNAVAILABLE.load(Ordering::SeqCst)
}

fn mark_unavailable() {
    UNAVAILABLE.store(true, Ordering::SeqCst);
}

enum InitState {
    Ready,
    Error(String),
    Unconnected,
}

struct StreamData {
    source: Arc<Mutex<rodio::mixer::MixerSource>>,
    errors: OutputErrors,
    init: Arc<(Mutex<Option<InitState>>, Condvar)>,
    ready: Arc<AtomicBool>,
    /// PipeWire 报告到设备前的延迟（纳秒）；供位置快照扣除预填充。
    latency_ns: AtomicI64,
}

impl StreamData {
    fn mark_runtime_loss(&self) {
        // 运行期失效只触发现有重连流程；重连时若初始化失败，open_output 会标记不可用并回退 ALSA。
        if self.ready.load(Ordering::SeqCst) {
            if let Ok(mut errors) = self.errors.lock() {
                *errors = Some(StreamFailure::DeviceLost);
            }
        }
    }

    /// wait_for_ready 返回后到 ready=true 之间可能已进入终态；补报一次 output loss。
    fn mark_pending_terminal(&self) {
        let (lock, _) = &*self.init;
        if matches!(
            lock.lock().unwrap().as_ref(),
            Some(InitState::Error(_)) | Some(InitState::Unconnected)
        ) {
            self.mark_runtime_loss();
        }
    }

    fn publish_state(&self, state: pw::stream::StreamState) {
        let (terminal, detail) = match &state {
            pw::stream::StreamState::Error(detail) => (true, Some(detail.clone())),
            pw::stream::StreamState::Unconnected => (true, None),
            _ => (false, None),
        };
        let update = match state {
            pw::stream::StreamState::Streaming => Some(InitState::Ready),
            pw::stream::StreamState::Error(detail) => Some(InitState::Error(detail)),
            pw::stream::StreamState::Unconnected => Some(InitState::Unconnected),
            _ => None,
        };
        if let Some(update) = update {
            let (lock, condvar) = &*self.init;
            let mut current = lock.lock().unwrap();
            // Error 是比 Unconnected 更具体的失败原因；错误后的断连不应把它覆盖掉，
            // 否则 wait_for_ready 会丢掉真实原因并等到 5 秒超时。
            let sticky_error = matches!(current.as_ref(), Some(InitState::Error(_)))
                && matches!(&update, InitState::Unconnected);
            if !sticky_error {
                *current = Some(update);
            }
            drop(current);
            condvar.notify_all();
        }
        if terminal && self.ready.load(Ordering::SeqCst) {
            let detail = detail.as_deref().unwrap_or("stream unconnected");
            log_event(
                LogLevel::Warn,
                LogTopic::Audio,
                "pipewire_stream_terminal",
                &[("detail", detail)],
            );
            self.mark_runtime_loss();
        }
    }
}

fn log_init_timeout() {
    let timeout_ms = INIT_TIMEOUT.as_millis().to_string();
    log_event(
        LogLevel::Warn,
        LogTopic::Audio,
        "pipewire_init_timeout",
        &[("timeout_ms", timeout_ms.as_str())],
    );
}

fn wait_for_ready(data: &StreamData) -> Result<(), pw::Error> {
    let (lock, condvar) = &*data.init;
    let deadline = Instant::now() + INIT_TIMEOUT;
    let mut state = lock.lock().unwrap();
    loop {
        match state.as_ref() {
            Some(InitState::Ready) => return Ok(()),
            Some(InitState::Error(detail)) => {
                log_event(
                    LogLevel::Warn,
                    LogTopic::Audio,
                    "pipewire_init_failed",
                    &[("detail", detail.as_str())],
                );
                return Err(pw::Error::CreationFailed);
            }
            Some(InitState::Unconnected) | None => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            log_init_timeout();
            return Err(pw::Error::CreationFailed);
        }
        let (next, timeout) = condvar.wait_timeout(state, remaining).unwrap();
        state = next;
        if timeout.timed_out() {
            // 通知与超时同时到达时，state 可能已经是 Ready/Error；先复核再判超时。
            if matches!(
                state.as_ref(),
                Some(InitState::Ready) | Some(InitState::Error(_))
            ) {
                continue;
            }
            log_init_timeout();
            return Err(pw::Error::CreationFailed);
        }
    }
}

pub struct PipeWireSink {
    data: Arc<StreamData>,
    _listener: pw::stream::StreamListener<Arc<StreamData>>,
    _stream: pw::stream::StreamRc,
    _context: pw::context::ContextRc,
    loop_: pw::thread_loop::ThreadLoopRc,
}

impl PipeWireSink {
    /// PipeWire 报告的设备前缓冲延迟；用于把“已送入流”的位置换算成“已听到”的位置。
    pub fn latency(&self) -> Duration {
        Duration::from_nanos(self.data.latency_ns.load(Ordering::SeqCst).max(0) as u64)
    }
}

impl Drop for PipeWireSink {
    fn drop(&mut self) {
        // 必须先停 loop 再让 context/core/stream 析构，避免回调访问已释放对象。
        self.loop_.stop();
    }
}

/// 打开 PipeWire 输出。失败时调用方应回退到现有 rodio/cpal 路径。
pub fn open_output(errors: OutputErrors) -> Result<AudioOutput, pw::Error> {
    let result = open_output_inner(errors);
    if result.is_ok() {
        UNAVAILABLE.store(false, Ordering::SeqCst);
    } else {
        mark_unavailable();
    }
    result
}

fn open_output_inner(errors: OutputErrors) -> Result<AudioOutput, pw::Error> {
    PW_INIT.call_once(pw::init);

    let channels = NonZero::new(CHANNELS as u16).unwrap();
    let rate = audio_config::sample_rate();
    let rate_text = rate.to_string();
    log_event(
        LogLevel::Info,
        LogTopic::Audio,
        "pipewire_rate_selected",
        &[("rate_hz", rate_text.as_str())],
    );
    let sample_rate = NonZero::new(rate).unwrap();
    let (mixer, source) = rodio::mixer::mixer(channels, sample_rate);
    // Mixer 没有输入源时会把自己从 Player 里摘掉；塞一个无声源保活。
    mixer.add(rodio::source::Zero::new(channels, sample_rate));

    // SAFETY: `ThreadLoopRc::new` 拉起独立 loop 线程；线程归 `LoopRc` 所有，
    // 成功时由 `PipeWireSink::drop` / 失败路径先 stop 再停线程，不会在 loop 运行时释放对象。
    let loop_ = unsafe { pw::thread_loop::ThreadLoopRc::new(Some("sodam-pipewire"), None)? };
    let data = Arc::new(StreamData {
        source: Arc::new(Mutex::new(source)),
        errors,
        init: Arc::new((Mutex::new(None), Condvar::new())),
        ready: Arc::new(AtomicBool::new(false)),
        latency_ns: AtomicI64::new(0),
    });

    let (context, stream, listener) = {
        let _guard = loop_.lock();
        let context = pw::context::ContextRc::new(&loop_, None)?;
        let core = context.connect_rc(None)?;
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "sodam",
            properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_ROLE => "Music",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::AUDIO_CHANNELS => CHANNELS.to_string(),
            },
        )?;

        let listener = stream
            .add_local_listener_with_user_data(data.clone())
            .process(|stream, data| {
                if let Ok(time) = stream.time() {
                    let rate = time.rate();
                    if rate.denom > 0 {
                        let ns = latency_ns_from_ticks(time.delay(), rate.num, rate.denom);
                        data.latency_ns.store(ns, Ordering::SeqCst);
                    }
                }
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                let Some(data_slice) = datas.first_mut() else {
                    return;
                };
                let frames = if let Some(slice) = data_slice.data() {
                    let frames = slice.len() / STRIDE;
                    // RT 回调里不能因锁中毒而 panic；拿不到 source 时填充静音。
                    let mut source = data.source.lock().ok();
                    for frame in 0..frames {
                        for channel in 0..CHANNELS as usize {
                            let sample = source
                                .as_mut()
                                .and_then(|source| source.next())
                                .unwrap_or(0.0);
                            let start = frame * STRIDE + channel * SAMPLE_BYTES;
                            slice[start..start + SAMPLE_BYTES]
                                .copy_from_slice(&sample.to_le_bytes());
                        }
                    }
                    frames
                } else {
                    0
                };
                let chunk = data_slice.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = STRIDE as _;
                *chunk.size_mut() = (STRIDE * frames) as _;
            })
            .state_changed(|_, data, _old, new| data.publish_state(new))
            .register()?;

        let mut audio_info = AudioInfoRaw::new();
        audio_info.set_format(AudioFormat::F32LE);
        audio_info.set_rate(rate);
        audio_info.set_channels(CHANNELS);
        let mut position = [0; spa::param::audio::MAX_CHANNELS];
        position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
        audio_info.set_position(position);

        let format_values = PodSerializer::serialize(
            Cursor::new(Vec::new()),
            &PodValue::Object(spa::pod::Object {
                type_: spa_sys::SPA_TYPE_OBJECT_Format,
                id: spa_sys::SPA_PARAM_EnumFormat,
                properties: audio_info.into(),
            }),
        )
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();

        // 显式协商 20ms buffer，避免默认 buffer 过大导致启动预填充把歌词位置抢前。
        let buffer_bytes = buffer_bytes_for_rate(rate);
        let buffer_values = PodSerializer::serialize(
            Cursor::new(Vec::new()),
            &PodValue::Object(spa::pod::Object {
                type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
                id: spa::param::ParamType::Buffers.as_raw(),
                properties: vec![
                    Property::new(spa_sys::SPA_PARAM_BUFFERS_buffers, PodValue::Int(3)),
                    Property::new(spa_sys::SPA_PARAM_BUFFERS_blocks, PodValue::Int(1)),
                    Property::new(spa_sys::SPA_PARAM_BUFFERS_size, PodValue::Int(buffer_bytes)),
                    Property::new(
                        spa_sys::SPA_PARAM_BUFFERS_stride,
                        PodValue::Int(STRIDE as i32),
                    ),
                    Property::new(spa_sys::SPA_PARAM_BUFFERS_align, PodValue::Int(4)),
                ],
            }),
        )
        .map_err(|_| pw::Error::CreationFailed)?
        .0
        .into_inner();

        let mut params = [
            Pod::from_bytes(&format_values).ok_or(pw::Error::CreationFailed)?,
            Pod::from_bytes(&buffer_values).ok_or(pw::Error::CreationFailed)?,
        ];
        // 不请求 RT_PROCESS：process 回调会从 rodio decoder 拉取样本，
        // 同步解码/读包不属于 RT-safe 工作，交给 PipeWire 普通数据线程更合适。
        if let Err(err) = stream.connect(
            Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        ) {
            let _ = stream.disconnect();
            return Err(err);
        }

        (context, stream, listener)
    };

    loop_.start();
    if let Err(err) = wait_for_ready(&data) {
        // 失败路径先主动断开流，避免把清理责任留给 loop stop 后的析构顺序。
        let _ = stream.disconnect();
        loop_.stop();
        return Err(err);
    }
    data.ready.store(true, Ordering::SeqCst);
    data.mark_pending_terminal();
    let sink = PipeWireSink {
        data,
        _listener: listener,
        _stream: stream,
        _context: context,
        loop_,
    };
    // PipeWire 自己负责路由，不复用 cpal 默认设备 ID 作为轮询基线；
    // 否则每次开原生流都要额外触发一次 ALSA/Pulse 设备枚举。
    Ok(AudioOutput::from_pipe_wire(sink, mixer, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_and_buffer_math() {
        assert_eq!(latency_ns_from_ticks(48_000, 1, 48_000), 1_000_000_000);
        assert_eq!(latency_ns_from_ticks(24_000, 1, 48_000), 500_000_000);
        assert_eq!(latency_ns_from_ticks(-10, 1, 48_000), 0);
        assert_eq!(latency_ns_from_ticks(100, 1, 0), 0);
        assert_eq!(buffer_bytes_for_rate(44_100), 7_056);
        assert_eq!(buffer_bytes_for_rate(48_000), 7_680);
        assert_eq!(buffer_bytes_for_rate(192_000), 30_720);
    }

    fn test_stream_data() -> StreamData {
        let (_, source) = rodio::mixer::mixer(
            NonZero::new(CHANNELS as u16).unwrap(),
            NonZero::new(audio_config::DEFAULT_SAMPLE_RATE).unwrap(),
        );
        StreamData {
            source: Arc::new(Mutex::new(source)),
            errors: Arc::new(Mutex::new(None)),
            init: Arc::new((Mutex::new(None), Condvar::new())),
            ready: Arc::new(AtomicBool::new(false)),
            latency_ns: AtomicI64::new(0),
        }
    }

    #[test]
    fn only_runtime_state_changes_mark_device_lost() {
        let data = test_stream_data();
        data.publish_state(pw::stream::StreamState::Error("init".into()));
        assert!(data.errors.lock().unwrap().is_none());
        assert!(matches!(
            data.init.0.lock().unwrap().as_ref(),
            Some(InitState::Error(_))
        ));

        data.ready.store(true, Ordering::SeqCst);
        data.mark_pending_terminal();
        assert_eq!(
            *data.errors.lock().unwrap(),
            Some(StreamFailure::DeviceLost)
        );

        *data.errors.lock().unwrap() = None;
        *data.init.0.lock().unwrap() = Some(InitState::Ready);
        data.publish_state(pw::stream::StreamState::Unconnected);
        assert_eq!(
            *data.errors.lock().unwrap(),
            Some(StreamFailure::DeviceLost)
        );
    }

    #[test]
    fn initialization_error_is_not_overwritten_by_unconnected() {
        let data = test_stream_data();
        data.publish_state(pw::stream::StreamState::Error("negotiation failed".into()));
        data.publish_state(pw::stream::StreamState::Unconnected);

        assert!(matches!(
            data.init.0.lock().unwrap().as_ref(),
            Some(InitState::Error(detail)) if detail == "negotiation failed"
        ));
    }
}
