use rodio::Source;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
struct EchoMemory {
    delay: Vec<f32>,
    previous: Vec<f32>,
}
impl EchoMemory {
    fn reset(&mut self, rate: u32, channels: u16) {
        let length = (rate as usize * 180 / 1000).max(1) * usize::from(channels);
        self.delay.clear();
        self.delay.resize(length, 0.);
        self.previous.clear();
        self.previous.resize(usize::from(channels), 0.);
    }
}

/// A finishing audio voice returns its delay line. The mixer thread only locks while moving a buffer.
#[derive(Clone)]
pub(super) struct EchoPool(Arc<Mutex<Vec<EchoMemory>>>);
impl Default for EchoPool {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Vec::with_capacity(super::MAX_VOICES))))
    }
}
impl EchoPool {
    pub(super) fn prepare(&self, rate: u32, channels: u16) {
        if self.0.lock().unwrap().len() < super::MAX_VOICES {
            let mut memory = EchoMemory::default();
            memory.reset(rate, channels);
            self.recycle(memory);
        }
    }
    pub(super) fn prepare_resident(&self, delay_samples: usize, channels: u16) {
        self.recycle(EchoMemory {
            delay: Vec::with_capacity(delay_samples),
            previous: Vec::with_capacity(usize::from(channels)),
        });
    }
    fn take(&self, rate: u32, channels: u16) -> EchoMemory {
        let mut memory = self.0.lock().unwrap().pop().unwrap_or_default();
        memory.reset(rate, channels);
        memory
    }
    fn recycle(&self, memory: EchoMemory) {
        let mut idle = self.0.lock().unwrap();
        if idle.len() < super::MAX_VOICES {
            idle.push(memory);
        }
    }
}

struct LowPass {
    cutoff: Arc<AtomicU32>,
    previous: Vec<f32>,
    hz: u32,
    coefficient: f32,
    rate: f32,
}
impl LowPass {
    fn new(rate: u32, previous: Vec<f32>, cutoff: Arc<AtomicU32>) -> Self {
        Self {
            cutoff,
            previous,
            hz: 0,
            coefficient: 1.,
            rate: rate as f32,
        }
    }
    fn sample(&mut self, channel: usize, input: f32) -> f32 {
        let hz = self.cutoff.load(Ordering::Relaxed);
        if hz != self.hz {
            self.hz = hz;
            self.coefficient = if hz == 0 {
                1.
            } else {
                1. - (-std::f32::consts::TAU * f32::from_bits(hz) / self.rate).exp()
            };
        }
        let last = &mut self.previous[channel];
        *last += self.coefficient * (input - *last);
        *last
    }
}
/// A channel-aligned 180 ms feedback delay. Smooth wet changes over 12 ms.
pub(super) struct FieldEcho<S> {
    source: S,
    pool: EchoPool,
    wet: Arc<AtomicU32>,
    filter: LowPass,
    mix: f32,
    smoothing: f32,
    delay: Vec<f32>,
    cursor: usize,
    tail: usize,
    channels: u16,
    rate: u32,
}
impl<S: Source<Item = i16>> FieldEcho<S> {
    pub(super) fn new(
        source: S,
        wet: Arc<AtomicU32>,
        cutoff: Arc<AtomicU32>,
        pool: EchoPool,
    ) -> Self {
        let channels = source.channels();
        let rate = source.sample_rate();
        let memory = pool.take(rate, channels);
        Self {
            source,
            pool,
            wet,
            filter: LowPass::new(rate, memory.previous, cutoff),
            mix: 0.,
            smoothing: 1. - (-1. / (0.012 * rate as f32 * channels as f32)).exp(),
            delay: memory.delay,
            cursor: 0,
            tail: 0,
            channels,
            rate,
        }
    }
}
impl<S> Drop for FieldEcho<S> {
    fn drop(&mut self) {
        self.pool.recycle(EchoMemory {
            delay: std::mem::take(&mut self.delay),
            previous: std::mem::take(&mut self.filter.previous),
        });
    }
}
impl<S: Source<Item = i16>> Iterator for FieldEcho<S> {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let dry = match self.source.next() {
            Some(v) => {
                self.tail = self.delay.len() * 6;
                f32::from(v) / 32768.
            }
            None if self.tail > 0 && self.mix > 0.0001 => {
                self.tail -= 1;
                0.
            }
            None => return None,
        };
        self.mix += (f32::from_bits(self.wet.load(Ordering::Relaxed)) - self.mix) * self.smoothing;
        let past = self.delay[self.cursor];
        self.delay[self.cursor] = dry + 0.34 * past;
        let filtered = self.filter.sample(
            self.cursor % self.channels as usize,
            (dry + self.mix * past * 0.72).clamp(-1., 1.),
        );
        self.cursor = (self.cursor + 1) % self.delay.len();
        Some(filtered)
    }
}
impl<S: Source<Item = i16>> Source for FieldEcho<S> {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn submerged_filter_attenuates_highs_and_restores_dry_channels() {
        let cutoff = Arc::new(AtomicU32::new(720f32.to_bits()));
        let mut filter = LowPass::new(24000, vec![0.; 2], cutoff.clone());
        let mut peak = 0f32;
        for i in 0..200 {
            let output = filter.sample(0, if i % 2 == 0 { 1. } else { -1. });
            if i > 100 {
                peak = peak.max(output.abs());
            }
            assert_eq!(filter.sample(1, 0.), 0.);
        }
        assert!(peak < 0.12);
        for _ in 0..200 {
            filter.sample(0, 1.);
        }
        assert!(filter.sample(0, 1.) > 0.99);
        cutoff.store(0, Ordering::Relaxed);
        assert_eq!(filter.sample(0, -1.), -1.);
    }
}
