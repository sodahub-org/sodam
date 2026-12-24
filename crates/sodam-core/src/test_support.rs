use std::time::Duration;

use rodio::{ChannelCount, SampleRate, Source};

pub(crate) struct SpanSource {
    spans: Vec<(u16, u32, Vec<f32>)>,
    index: usize,
    pos: usize,
}

impl SpanSource {
    pub(crate) fn new(spans: Vec<(u16, u32, Vec<f32>)>) -> Self {
        Self {
            spans,
            index: 0,
            pos: 0,
        }
    }

    fn current(&self) -> Option<&(u16, u32, Vec<f32>)> {
        self.spans.get(self.index)
    }
}

impl Iterator for SpanSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let (_, _, samples) = self.spans.get(self.index)?;
        if self.pos >= samples.len() {
            return None;
        }
        let sample = samples[self.pos];
        self.pos += 1;
        if self.pos == samples.len() {
            self.index += 1;
            self.pos = 0;
        }
        Some(sample)
    }
}

impl Source for SpanSource {
    fn current_span_len(&self) -> Option<usize> {
        self.current().map(|(_, _, samples)| samples.len())
    }

    fn channels(&self) -> ChannelCount {
        self.current().map_or(
            ChannelCount::new(1).expect("1 channel"),
            |(channels, _, _)| ChannelCount::new(*channels).expect("channels"),
        )
    }

    fn sample_rate(&self) -> SampleRate {
        self.current()
            .map_or(SampleRate::new(48_000).expect("48k"), |(_, rate, _)| {
                SampleRate::new(*rate).expect("rate")
            })
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }

    fn try_seek(&mut self, _pos: Duration) -> Result<(), rodio::source::SeekError> {
        if self.index + 1 < self.spans.len() {
            self.index += 1;
            self.pos = 0;
        }
        Ok(())
    }
}

pub(crate) fn rms<I>(samples: I) -> f64
where
    I: IntoIterator,
    I::Item: Into<f64>,
{
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for sample in samples {
        let sample = sample.into();
        sum += sample * sample;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64).sqrt()
    }
}
