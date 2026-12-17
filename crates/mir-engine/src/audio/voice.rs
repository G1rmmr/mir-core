//! A fixed-format source for the output mixer. Pitch changes advance the source cursor
//! between complete channel frames without rebuilding Rodio's device-rate converter.
use crate::audio_mix::PreparedStrip;
use rodio::Source;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
pub(super) struct VoiceControls {
    volume: AtomicU32,
    speed: AtomicU32,
    pan: AtomicU32,
    pub(super) paused: AtomicBool,
    pub(super) stopped: AtomicBool,
}

pub(super) struct VoiceMix {
    pub volume: f32,
    pub speed: f32,
    pub pan: f32,
}

impl VoiceMix {
    pub(super) fn centered(volume: f32, speed: f32) -> Self {
        Self { volume, speed, pan: 0. }
    }
}

impl VoiceControls {
    pub(super) fn set_mix(&self, mix: VoiceMix) {
        self.set_mix_paused(mix, false);
    }

    pub(super) fn set_mix_paused(&self, mix: VoiceMix, paused: bool) {
        self.volume.store(mix.volume.to_bits(), Ordering::Relaxed);
        self.speed.store(mix.speed.to_bits(), Ordering::Relaxed);
        self.pan.store(mix.pan.to_bits(), Ordering::Relaxed);
        self.paused.store(paused, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn apply<S: Source<Item = f32> + Send + 'static>(
        self: &Arc<Self>,
        source: S,
        spatial: bool,
    ) -> VoiceSource<S> {
        self.apply_mixed(source, spatial, PreparedStrip::default())
    }

    pub(super) fn apply_mixed<S: Source<Item = f32> + Send + 'static>(
        self: &Arc<Self>,
        mut source: S,
        spatial: bool,
        strip: PreparedStrip,
    ) -> VoiceSource<S> {
        self.stopped.store(false, Ordering::Relaxed);
        let channels = usize::from(source.channels());
        let rate = source.sample_rate();
        let mut frames = Frames::new(channels);
        let (first, second) = frames.pair(channels);
        let current = fill(&mut source, first);
        let following = current && fill(&mut source, second);
        VoiceSource {
            source,
            controls: self.clone(),
            frames,
            source_channels: channels,
            channels: usize::from(output_channels(channels as u16, spatial)),
            rate,
            channel: 0,
            current,
            following,
            first: true,
            fraction: 0.,
            speed: 1.,
            gains: [1.; 2],
            paused: false,
            strip,
            filter_history: [[0.; 4]; 8],
            extra_history: (8..channels).map(|_| [0.; 4]).collect(),
        }
    }
}

pub(super) fn output_channels(channels: u16, spatial: bool) -> u16 {
    if spatial && channels == 1 { 2 } else { channels }
}

enum Frames {
    Surround([f32; 16]),
    Other(Vec<f32>),
}

impl Frames {
    fn new(channels: usize) -> Self {
        if channels <= 8 {
            Self::Surround([0.; 16])
        } else {
            Self::Other(vec![0.; 2 * channels])
        }
    }
    fn pair(&mut self, channels: usize) -> (&mut [f32], &mut [f32]) {
        let data = match self {
            Self::Surround(data) => &mut data[..channels * 2],
            Self::Other(data) => data.as_mut_slice(),
        };
        data.split_at_mut(channels)
    }
}

fn fill(source: &mut impl Iterator<Item = f32>, frame: &mut [f32]) -> bool {
    for out in frame {
        let Some(sample) = source.next() else {
            return false;
        };
        *out = sample;
    }
    true
}

pub(super) struct VoiceSource<S> {
    source: S,
    controls: Arc<VoiceControls>,
    frames: Frames,
    source_channels: usize,
    channels: usize,
    rate: u32,
    channel: usize,
    current: bool,
    following: bool,
    first: bool,
    fraction: f64,
    speed: f64,
    gains: [f32; 2],
    paused: bool,
    strip: PreparedStrip,
    filter_history: [[f32; 4]; 8],
    extra_history: Vec<[f32; 4]>,
}

impl<S: Source<Item = f32>> Iterator for VoiceSource<S> {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if !self.current {
            return None;
        }
        if self.channel == 0 {
            if self.controls.stopped.load(Ordering::Relaxed) {
                return None;
            }
            self.speed = f64::from(f32::from_bits(self.controls.speed.load(Ordering::Relaxed)));
            let volume = f32::from_bits(self.controls.volume.load(Ordering::Relaxed));
            self.gains = if self.channels == 2 {
                let pan = f32::from_bits(self.controls.pan.load(Ordering::Relaxed));
                [volume * (1. - pan.max(0.)), volume * (1. + pan.min(0.))]
            } else {
                [volume; 2]
            };
            self.paused = self.controls.paused.load(Ordering::Relaxed);
        }
        let (a, b) = self.frames.pair(self.source_channels);
        let (here, next) = if self.first { (a, b) } else { (b, a) };
        let source_channel = self.channel.min(self.source_channels - 1);
        let value = here[source_channel];
        let gain = self.gains[self.channel.min(1)];
        let value = if self.paused {
            0.
        } else if self.following {
            (value + (next[source_channel] - value) * self.fraction as f32) * gain
        } else {
            value * gain
        };
        let value = if self.paused {
            value
        } else {
            let history = if self.channel < self.filter_history.len() {
                &mut self.filter_history[self.channel]
            } else {
                &mut self.extra_history[self.channel - self.filter_history.len()]
            };
            self.strip.sample(value, history)
        };
        self.channel += 1;
        if self.channel == self.channels {
            self.channel = 0;
            if !self.paused {
                self.fraction += self.speed;
                while self.fraction >= 1. {
                    self.fraction -= 1.;
                    self.current = self.following;
                    if !self.current {
                        break;
                    }
                    let (a, b) = self.frames.pair(self.source_channels);
                    self.following = fill(&mut self.source, if self.first { a } else { b });
                    self.first = !self.first;
                }
            }
        }
        Some(value)
    }
}
impl<S: Source<Item = f32>> Source for VoiceSource<S> {
    fn channels(&self) -> u16 {
        self.channels as u16
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}
