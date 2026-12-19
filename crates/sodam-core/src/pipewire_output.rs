//! Linux 原生 PipeWire 输出后端。
//!
//! 只替换 rodio 的“PCM 输出到设备”层：解码、seek、音量、暂停仍由 rodio
//! `Mixer` / `Player` 完成。`MixerSource` 产出的 f32 样本由 PipeWire 的
//! process 回调写入 F32LE 流；PipeWire 自己把流接到默认 sink。

use std::{
    io::Cursor,
    num::NonZero,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, Once,
    },
    time::{Duration, Instant},
};

use libspa_sys as spa_sys;
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::{
    param::audio::{AudioFormat, AudioInfoRaw},
    pod::{serialize::PodSerializer, Pod, Value as PodValue},
    utils::Direction,
};

use crate::{
    audio::{AudioOutput, OutputErrors, StreamFailure},
    log_outlet::{log_event, LogLevel, LogTopic},
};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const SAMPLE_BYTES: usize = std::mem::size_of::<f32>();
const STRIDE: usize = SAMPLE_BYTES * CHANNELS as usize;
const INIT_TIMEOUT: Duration = Duration::from_secs(5);

static PW_INIT: Once = Once::new();
static UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// 本次进程内 PipeWire 是否已经失败过；失败后重连应直接走 ALSA。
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
        let is_error = matches!(&state, pw::stream::StreamState::Error(_));
        let is_unconnected = matches!(&state, pw::stream::StreamState::Unconnected);
        let update = match state {
            pw::stream::StreamState::Streaming => Some(InitState::Ready),
            pw::stream::StreamState::Error(detail) => Some(InitState::Error(detail)),
            pw::stream::StreamState::Unconnected => Some(InitState::Unconnected),
            _ => None,
        };
        if let Some(update) = update {
            let (lock, condvar) = &*self.init;
            *lock.lock().unwrap() = Some(update);
            condvar.notify_all();
        }
        if is_error || is_unconnected {
            self.mark_runtime_loss();
        }
    }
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
            log_event(
                LogLevel::Warn,
                LogTopic::Audio,
                "pipewire_init_timeout",
                &[("timeout_ms", INIT_TIMEOUT.as_millis().to_string().as_str())],
            );
            return Err(pw::Error::CreationFailed);
        }
        let (next, timeout) = condvar.wait_timeout(state, remaining).unwrap();
        state = next;
        if timeout.timed_out() {
            log_event(
                LogLevel::Warn,
                LogTopic::Audio,
                "pipewire_init_timeout",
                &[("timeout_ms", INIT_TIMEOUT.as_millis().to_string().as_str())],
            );
            return Err(pw::Error::CreationFailed);
        }
    }
}

pub struct PipeWireSink {
    #[allow(dead_code)]
    data: Arc<StreamData>,
    _listener: pw::stream::StreamListener<Arc<StreamData>>,
    _stream: pw::stream::StreamRc,
    _context: pw::context::ContextRc,
    loop_: pw::thread_loop::ThreadLoopRc,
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
    let sample_rate = NonZero::new(SAMPLE_RATE).unwrap();
    let (mixer, source) = rodio::mixer::mixer(channels, sample_rate);
    // Mixer 没有输入源时会把自己从 Player 里摘掉；塞一个无声源保活。
    mixer.add(rodio::source::Zero::new(channels, sample_rate));

    let loop_ = unsafe { pw::thread_loop::ThreadLoopRc::new(Some("sodam-pipewire"), None)? };
    let data = Arc::new(StreamData {
        source: Arc::new(Mutex::new(source)),
        errors,
        init: Arc::new((Mutex::new(None), Condvar::new())),
        ready: Arc::new(AtomicBool::new(false)),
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
        audio_info.set_rate(SAMPLE_RATE);
        audio_info.set_channels(CHANNELS);
        let mut position = [0; spa::param::audio::MAX_CHANNELS];
        position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
        audio_info.set_position(position);

        let values = PodSerializer::serialize(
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
        let mut params = [Pod::from_bytes(&values).ok_or(pw::Error::CreationFailed)?];
        stream.connect(
            Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )?;

        (context, stream, listener)
    };

    loop_.start();
    if let Err(err) = wait_for_ready(&data) {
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
    Ok(AudioOutput::from_pipe_wire(
        sink,
        mixer,
        crate::audio::probe_default_output_id(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_describe_f32le_stereo() {
        assert_eq!(SAMPLE_BYTES, 4);
        assert_eq!(STRIDE, 8);
        assert_eq!(CHANNELS, 2);
    }

    #[test]
    fn only_runtime_state_changes_mark_device_lost() {
        let (_, source) = rodio::mixer::mixer(
            NonZero::new(CHANNELS as u16).unwrap(),
            NonZero::new(SAMPLE_RATE).unwrap(),
        );
        let data = StreamData {
            source: Arc::new(Mutex::new(source)),
            errors: Arc::new(Mutex::new(None)),
            init: Arc::new((Mutex::new(None), Condvar::new())),
            ready: Arc::new(AtomicBool::new(false)),
        };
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
}
