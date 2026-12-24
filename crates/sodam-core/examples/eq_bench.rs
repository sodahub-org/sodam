//! EQ DSP 单核性能基准：48k / 192k 立体声、10 段全 +12 dB，量处理耗时与实时预算占比。
//!
//! `cargo run --release -p sodam-core --example eq_bench`
//!
//! 每档先跑 0.5 秒预热让滤波器与限幅器进入稳态，再跑 3 轮、每轮 10 秒音频。
//! 输出处理秒 / 音频秒、单核占比、ns/帧、64 帧实时预算占比与是否达标
//! （48k ≤ 0.5%，192k ≤ 2%）。超标时进程以非零码退出，方便手动复现。

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rodio::{ChannelCount, SampleRate, Source};
use sodam_core::eq::{BandGains, EqControl, EqSettings, EqSource, BAND_COUNT};

const ROUNDS: usize = 3;
const SECONDS_PER_ROUND: u32 = 10;
const FRAMES_PER_BLOCK: f64 = 64.0;

/// 循环播放一段预生成的正弦缓冲：源本身只做一次数组读取，计时几乎全是 EQ DSP。
struct LoopSource {
    data: Vec<f32>,
    pos: usize,
    sample_rate: u32,
}

impl LoopSource {
    fn new(sample_rate: u32) -> Self {
        let frames = sample_rate as usize;
        let mut data = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let value = (0.5
                * (2.0 * std::f64::consts::PI * 440.0 * frame as f64 / f64::from(sample_rate))
                    .sin()) as f32;
            data.push(value);
            data.push(-value);
        }
        Self {
            data,
            pos: 0,
            sample_rate,
        }
    }
}

impl Iterator for LoopSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let sample = self.data[self.pos];
        self.pos += 1;
        if self.pos == self.data.len() {
            self.pos = 0;
        }
        Some(sample)
    }
}

impl Source for LoopSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        ChannelCount::new(2).expect("2 channels")
    }

    fn sample_rate(&self) -> SampleRate {
        SampleRate::new(self.sample_rate).expect("sample rate")
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

fn main() {
    println!("采样率 | 音频秒 | 处理秒 | 单核占比 | ns/帧 | 64帧预算占比 | 结果");
    let mut all_passed = true;
    for (rate, limit_pct) in [(48_000u32, 0.5f64), (192_000u32, 2.0f64)] {
        let settings = EqSettings {
            enabled: true,
            preset: "custom".to_string(),
            bands: BandGains([12.0; BAND_COUNT]),
            ..Default::default()
        };
        let control = Arc::new(EqControl::new());
        control.set_eq(&settings);
        let mut source = EqSource::new(LoopSource::new(rate), control);

        let channels = 2u64;
        let frames = u64::from(rate) * u64::from(SECONDS_PER_ROUND);
        let samples = frames * channels;
        let warmup_samples = (u64::from(rate) / 2) * channels;
        for _ in 0..warmup_samples {
            let _ = black_box(source.next());
        }

        let mut total = Duration::ZERO;
        for _ in 0..ROUNDS {
            let start = Instant::now();
            for _ in 0..samples {
                let _ = black_box(source.next());
            }
            total += start.elapsed();
        }

        let audio_secs = f64::from(SECONDS_PER_ROUND) * ROUNDS as f64;
        let processed_secs = total.as_secs_f64();
        let single_core_pct = processed_secs / audio_secs * 100.0;
        let total_frames = frames * ROUNDS as u64;
        let ns_per_frame = processed_secs * 1e9 / total_frames as f64;
        let block_budget_ns = FRAMES_PER_BLOCK / f64::from(rate) * 1e9;
        let budget_pct = ns_per_frame * FRAMES_PER_BLOCK / block_budget_ns * 100.0;
        let passed = single_core_pct <= limit_pct;
        all_passed &= passed;
        println!(
            "{rate:>6} | {audio_secs:>6.1} | {processed_secs:>6.3} | {single_core_pct:>7.3}% | {ns_per_frame:>6.1} | {budget_pct:>7.3}% | {}",
            if passed { "达标" } else { "超标" }
        );
    }
    if !all_passed {
        std::process::exit(1);
    }
}
