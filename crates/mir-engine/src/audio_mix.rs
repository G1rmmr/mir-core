//! Per-scene audio mix: three buses, each with a gain, a mute switch and a chain of filters.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Mixer bus a sound plays through.
pub enum Bus {
    /// Music bus.
    Music,
    /// Sound effects bus; the default.
    #[default]
    Effects,
    /// Dialogue bus.
    Dialogue,
}

impl Bus {
    /// Returns true for the default bus, [`Bus::Effects`].
    pub fn is_default(&self) -> bool {
        *self == Self::Effects
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
/// Scene audio mix with one strip per [`Bus`]; every strip defaults to unity gain with no filters.
pub struct Mix {
    /// Strip for [`Bus::Music`].
    pub music: Strip,
    /// Strip for [`Bus::Effects`].
    pub effects: Strip,
    /// Strip for [`Bus::Dialogue`].
    pub dialogue: Strip,
}

impl Mix {
    /// Returns true when every strip has its default settings.
    pub fn is_default(&self) -> bool {
        self.music.is_default() && self.effects.is_default() && self.dialogue.is_default()
    }

    /// Checks that each strip has a gain in `[0, 2]`, at most four filters, and filter frequencies in `[20, 20000]` Hz.
    pub fn validate(&self) -> Result<(), String> {
        for strip in [&self.music, &self.effects, &self.dialogue] {
            if !(0.0..=2.).contains(&strip.gain)
                || strip.effects.len() > 4
                || strip.effects.iter().any(|stage| match *stage {
                    Effect::LowPass { hz } | Effect::HighPass { hz } => {
                        !(20.0..=20_000.).contains(&hz)
                    }
                })
            {
                return Err("Invalid audio mix gain, filter frequency or effect count".into());
            }
        }
        Ok(())
    }

    /// Returns the strip for `bus`.
    pub fn strip(&self, bus: Bus) -> &Strip {
        match bus {
            Bus::Music => &self.music,
            Bus::Effects => &self.effects,
            Bus::Dialogue => &self.dialogue,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
/// Settings of one mixer bus.
pub struct Strip {
    /// Linear gain multiplier in `[0, 2]`; defaults to 1.
    pub gain: f32,
    /// Silences the bus; defaults to false.
    pub mute: bool,
    /// Filters applied in order, at most four; defaults to none.
    pub effects: Vec<Effect>,
}

impl Default for Strip {
    fn default() -> Self {
        Self {
            gain: 1.,
            mute: false,
            effects: Vec::new(),
        }
    }
}

impl Strip {
    fn is_default(&self) -> bool {
        self.gain == 1. && !self.mute && self.effects.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "filter", rename_all = "snake_case", deny_unknown_fields)]
/// One-pole filter in a strip, tagged by its `filter` field. The cutoff `hz` is in hertz and must lie in `[20, 20000]`.
pub enum Effect {
    /// Low-pass filter with cutoff `hz`.
    LowPass {
        /// Cutoff frequency in hertz, in `[20, 20000]`.
        hz: f32,
    },
    /// High-pass filter with cutoff `hz`.
    HighPass {
        /// Cutoff frequency in hertz, in `[20, 20000]`.
        hz: f32,
    },
}

#[cfg(all(feature = "native-audio", not(target_arch = "wasm32")))]
#[derive(Clone, Copy)]
pub(crate) struct PreparedStrip {
    gain: f32,
    filters: [Option<(f32, bool)>; 4],
}

#[cfg(all(feature = "native-audio", not(target_arch = "wasm32")))]
impl Default for PreparedStrip {
    fn default() -> Self {
        Self {
            gain: 1.,
            filters: [None; 4],
        }
    }
}

#[cfg(all(feature = "native-audio", not(target_arch = "wasm32")))]
impl PreparedStrip {
    pub(crate) fn new(strip: &Strip, rate: u32) -> Self {
        let mut result = Self {
            gain: if strip.mute { 0. } else { strip.gain },
            ..Self::default()
        };
        for (slot, effect) in result.filters.iter_mut().zip(&strip.effects) {
            let (hz, high_pass) = match *effect {
                Effect::LowPass { hz } => (hz, false),
                Effect::HighPass { hz } => (hz, true),
            };
            let coefficient = 1. - (-std::f32::consts::TAU * hz / rate.max(1) as f32).exp();
            *slot = Some((coefficient, high_pass));
        }
        result
    }

    pub(crate) fn sample(&self, mut value: f32, state: &mut [f32; 4]) -> f32 {
        for ((coefficient, high_pass), state) in self.filters.iter().flatten().zip(state) {
            *state += (value - *state) * coefficient;
            value = if *high_pass { value - *state } else { *state };
        }
        value * self.gain
    }
}
