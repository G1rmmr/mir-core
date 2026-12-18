//! Native playback adapter. Volume membership and contact timing live in the simulation.
mod deployed;
pub use deployed::GameAudio;
mod filter;
mod voice;
use crate::{Project, SoundClip};
use crate::audio_mix::PreparedStrip;
use filter::{EchoPool, FieldEcho};
use voice::{VoiceControls, VoiceMix};
const MAX_VOICES: usize = 128;
use rodio::{Decoder, OutputStream, OutputStreamHandle, Source};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

type ClipSource = Box<dyn Source<Item = i16> + Send>;
type AudioDecoder = Decoder<Cursor<Arc<[u8]>>>;

#[derive(Clone)]
enum CueSource {
    Samples(rodio::source::Buffered<ClipSource>),
    Stream { bytes: Arc<[u8]>, clip: SoundClip },
}

impl CueSource {
    // Bound each cue's decoded working set. Music and long recordings can keep streaming.
    const MAX_SAMPLES: usize = 1 << 20;

    fn prepare(bytes: Arc<[u8]>, clip: SoundClip, source: AudioDecoder) -> Self {
        let samples = clip_source(source, &clip).buffered();
        if samples.clone().take(Self::MAX_SAMPLES + 1).count() <= Self::MAX_SAMPLES {
            Self::Samples(samples)
        } else {
            Self::Stream { bytes, clip }
        }
    }

    fn playback(&self, looping: bool) -> Option<ClipSource> {
        match self {
            Self::Samples(samples) if looping => {
                let first = samples.clone();
                Some(Box::new(LoopClip {
                    current: first.clone(),
                    restart: move || Some(first.clone()),
                }))
            }
            Self::Samples(samples) => Some(Box::new(samples.clone())),
            Self::Stream { bytes, clip } => {
                let (bytes, clip) = (bytes.clone(), clip.clone());
                let restart = move || {
                    Decoder::new(Cursor::new(bytes.clone()))
                        .ok()
                        .map(|source| clip_source(source, &clip))
                };
                let current = restart()?;
                if looping {
                    Some(Box::new(LoopClip { current, restart }))
                } else {
                    Some(current)
                }
            }
        }
    }
}

/// Restart short loops from their decoded samples. Long loops reopen the original bounded
/// segment at its boundary instead of buffering an entire recording on the audio thread.
struct LoopClip<S, F> {
    current: S,
    restart: F,
}
impl<S: Source<Item = i16>, F: FnMut() -> Option<S>> Iterator for LoopClip<S, F> {
    type Item = i16;
    fn next(&mut self) -> Option<i16> {
        if let Some(sample) = self.current.next() {
            return Some(sample);
        }
        self.current = (self.restart)()?;
        self.current.next()
    }
}
impl<S: Source<Item = i16>, F: FnMut() -> Option<S>> Source for LoopClip<S, F> {
    fn current_frame_len(&self) -> Option<usize> {
        self.current.current_frame_len()
    }
    fn sample_rate(&self) -> u32 {
        self.current.sample_rate()
    }
    fn channels(&self) -> u16 {
        self.current.channels()
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[derive(Default)]
struct CueVoice {
    controls: Arc<VoiceControls>,
    sound: Uuid,
    gain: f32,
    radius: Option<f32>,
    motion: Option<(f32, f32)>,
    looping: bool,
}

impl CueVoice {
    fn stop_orphaned_loop(&self, runtime: &crate::runtime::Runtime) {
        if self.looping && runtime.resolve(self.sound).is_none() {
            self.controls.stopped.store(true, Ordering::Relaxed);
        }
    }
}

// The runtime keeps the same row for a prefab slot and changes its ID on reuse.
// Match Spawner's order: prefab ID, instance, then node. No maps grow during play.
fn prefab_rows(project: &Project) -> impl Iterator<Item = &crate::Entity> {
    project.prefabs.values().flat_map(|prefab| {
        (0..prefab.max_instances).flat_map(move |_| &prefab.entities)
    })
}

struct SpawnAutoplay {
    row: usize,
    live: Uuid,
    looping: bool,
}

impl SpawnAutoplay {
    fn resume(&mut self, scene: &crate::Scene) {
        if !self.looping {
            self.live = scene.entities.get(self.row).map_or(Uuid::nil(), |entity| entity.id);
        }
    }

    fn start(&mut self, scene: &crate::Scene) -> Option<Uuid> {
        let id = scene.entities.get(self.row)?.id;
        let previous = std::mem::replace(&mut self.live, id);
        (!id.is_nil() && id != previous).then_some(id)
    }
}

fn mix_at_listener(
    runtime: &crate::runtime::Runtime,
    id: Uuid,
    gain: f32,
    radius: Option<f32>,
    motion: &mut Option<(f32, f32)>,
) -> VoiceMix {
    let (spatial, pan, doppler) = radius.map_or((1., 0., 1.), |r| {
        let offset = runtime.sound_offset(id);
        let distance = offset.length();
        let falloff = (1. - distance / r).clamp(0., 1.).powi(2);
        let transmission = if falloff > 0. && runtime.sound_occluded(id) { 0.35 } else { 1. };
        let now = runtime.sound_time();
        let doppler = motion.replace((now, distance)).map_or(1., |(then, old)| {
            let elapsed = now - then;
            let speed = (distance - old) / elapsed;
            const SOUND_SPEED: f32 = 343.;
            if elapsed > 0. && speed.abs() < SOUND_SPEED * 0.5 {
                SOUND_SPEED / (SOUND_SPEED + speed)
            } else {
                1.
            }
        });
        (falloff * transmission, (offset.x / r).clamp(-1., 1.), doppler)
    });
    VoiceMix {
        volume: gain * spatial * runtime.options.volume(),
        speed: runtime.listener_mix().playback_rate * doppler,
        pan,
    }
}

/// Entities whose sounds the scene plays as cues. With `script_sounds` (a script calls
/// `play_sound`), every entity with a sound clip is a target.
fn cue_targets(scene: &crate::Scene, script_sounds: bool) -> BTreeSet<Uuid> {
    let scripted = scene
        .entities
        .iter()
        .filter(move |e| script_sounds && e.sound.as_ref().is_some_and(|s| s.source.is_some()))
        .map(|e| e.id);
    scene
        .entities
        .iter()
        .filter_map(|e| e.audio_volume)
        .flat_map(|v| [v.step, v.wet_step, v.enter, v.exit])
        .flatten()
        .chain(
            scene
                .entities
                .iter()
                .filter_map(|e| e.door_sequence.as_ref()?.sound),
        )
        .chain(scene.sequences.iter().flat_map(|sequence| &sequence.cues).filter_map(|cue| {
            match cue.action {
                crate::direction::Action::Sound { entity, .. } => Some(entity),
                _ => None,
            }
        }))
        .chain(scripted)
        .collect()
}

/// Whether a Rust script of `project` starts sound cues.
fn project_script_sounds(project: &Project) -> bool {
    use base64::Engine as _;
    project.rust_modules.values().any(|encoded| {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .is_ok_and(|bytes| crate::script_vm::plays_sounds(&bytes))
    })
}

/// Native audio playback for one scene: autoplay sounds and cues triggered by the runtime.
#[derive(Default)]
pub struct SceneAudio {
    paused: AtomicBool,
    wet: Arc<AtomicU32>,
    cutoff: Arc<AtomicU32>,
    effects: bool,
    echo_pool: EchoPool,
    output: Option<(OutputStream, OutputStreamHandle)>,
    cues: BTreeMap<usize, (CueSource, f32, Option<f32>, PreparedStrip)>,
    spawn_autoplay: Vec<SpawnAutoplay>,
    autoplay: Vec<CueVoice>,
    cue_voices: Vec<CueVoice>,
    active_cues: usize,
}
impl SceneAudio {
    /// Starts audio for the project's current scene; see [`SceneAudio::for_scene`].
    pub fn start(
        project: &Project,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> (Self, Vec<crate::runtime::Diagnostic>) {
        Self::prepare(
            &project.scene,
            project.scene.entities.len(),
            prefab_rows(project),
            project_script_sounds(project),
            false,
            false,
            read,
        )
    }
    /// Loads the scene's autoplay and cue sounds through `read`, keyed by source path, and starts autoplay sounds.
    ///
    /// Sounds that fail to load or play, including when no audio output exists, are skipped and reported as diagnostics.
    pub fn for_scene(
        scene: &crate::Scene,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> (Self, Vec<crate::runtime::Diagnostic>) {
        Self::for_scene_with_script_sounds(scene, false, read)
    }

    /// Like [`SceneAudio::for_scene`]; with `script_sounds` (see
    /// [`crate::runtime::Runtime::script_sounds`]) every entity with a sound clip is
    /// prepared as a cue a script may start.
    pub fn for_scene_with_script_sounds(
        scene: &crate::Scene,
        script_sounds: bool,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> (Self, Vec<crate::runtime::Diagnostic>) {
        Self::for_scene_with_pause(scene, script_sounds, false, read)
    }

    /// Prepares a scene like [`Self::for_scene_with_script_sounds`] and sets the
    /// debugger pause state before any autoplay voice reaches the mixer.
    pub fn for_scene_with_pause(
        scene: &crate::Scene,
        script_sounds: bool,
        paused: bool,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> (Self, Vec<crate::runtime::Diagnostic>) {
        Self::prepare(scene, scene.entities.len(), std::iter::empty(), script_sounds, paused, false, read)
    }

    fn prepare<'a>(
        scene: &'a crate::Scene,
        authored: usize,
        extra: impl Iterator<Item = &'a crate::Entity>,
        script_sounds: bool,
        paused: bool,
        resuming: bool,
        mut read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> (Self, Vec<crate::runtime::Diagnostic>) {
        let targets = cue_targets(scene, script_sounds);
        let mut audio = Self {
            paused: AtomicBool::new(paused),
            effects: scene
                .entities
                .iter()
                .any(|e| e.physics_field.is_some() || e.audio_volume.is_some()),
            ..Default::default()
        };
        let mut warnings = vec![];
        let mut cache = BTreeMap::new();
        let mut shared: BTreeMap<&str, Vec<(&SoundClip, CueSource)>> = BTreeMap::new();
        for (row, entity) in scene.entities.iter().chain(extra).enumerate() {
            let reserved = row >= authored || entity.id.is_nil();
            let targeted = if reserved { script_sounds } else { targets.contains(&entity.id) };
            let Some(sound) = entity
                .sound
                .as_ref()
                .filter(|s| s.autoplay || targeted)
            else {
                continue;
            };
            let Some(path) = sound.source.as_deref() else {
                continue;
            };
            let loaded = (|| -> Result<(), String> {
                let bytes = match cache.entry(path) {
                    std::collections::btree_map::Entry::Occupied(e) => Arc::clone(e.get()),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        Arc::clone(e.insert(Arc::<[u8]>::from(read(path)?)))
                    }
                };
                let source = Decoder::new(Cursor::new(bytes.clone())).map_err(|e| e.to_string())?;
                let strip = PreparedStrip::new(scene.audio_mix.strip(sound.bus), source.sample_rate());
                if audio.output.is_none() {
                    audio.output = Some(
                        OutputStream::try_default()
                            .map_err(|e| format!("Audio output unavailable: {e}"))?,
                    );
                }
                let is_cue = targeted || reserved;
                let looping = sound.clip.looping && sound.clip.breakpoint.is_none();
                let autoplay = if is_cue || looping {
                    if is_cue && audio.effects {
                        audio
                            .echo_pool
                            .prepare(source.sample_rate(), source.channels());
                    }
                    let cue = if reserved {
                        let variants = shared.entry(path).or_default();
                        if let Some((_, cue)) = variants.iter().find(|(clip, _)| **clip == sound.clip) {
                            cue.clone()
                        } else {
                            let cue = CueSource::prepare(bytes, sound.clip.clone(), source);
                            variants.push((&sound.clip, cue.clone()));
                            cue
                        }
                    } else {
                        CueSource::prepare(bytes, sound.clip.clone(), source)
                    };
                    let autoplay = if sound.autoplay && reserved {
                        let mut entry = SpawnAutoplay { row, live: Uuid::nil(), looping };
                        if resuming {
                            entry.resume(scene);
                        }
                        audio.spawn_autoplay.push(entry);
                        None
                    } else if sound.autoplay && (!resuming || looping) {
                        Some(
                            cue.playback(looping)
                                .ok_or("Could not restart audio clip")?,
                        )
                    } else {
                        None
                    };
                    if is_cue {
                        audio
                            .cues
                            .insert(row, (cue, sound.volume, sound.radius, strip));
                    }
                    autoplay
                } else if !resuming {
                    Some(clip_source(source, &sound.clip))
                } else {
                    None
                };
                if let Some(source) = autoplay {
                    audio.play_autoplay(entity.id, sound.volume, sound.radius, source, strip)?;
                }
                Ok(())
            })();
            if let Err(message) = loaded {
                warnings.push(crate::runtime::Diagnostic {
                    severity: crate::runtime::DiagnosticSeverity::Notice,
                    entity: Some(entity.id),
                    file: path.into(),
                    message,
                });
            }
        }
        if !audio.cues.is_empty() {
            audio.cue_voices.resize_with(MAX_VOICES, CueVoice::default);
        }
        (audio, warnings)
    }
    fn play_autoplay(
        &mut self,
        id: Uuid,
        gain: f32,
        radius: Option<f32>,
        source: ClipSource,
        strip: PreparedStrip,
    ) -> Result<(), String> {
        let handle = &self.output.as_ref().ok_or("Audio output unavailable")?.1;
        let voice = CueVoice {
            sound: id,
            gain,
            radius,
            ..Default::default()
        };
        voice.controls.set_mix_paused(
            VoiceMix::centered(gain, 1.),
            self.paused.load(Ordering::Relaxed),
        );
        self.play_source(handle, &voice.controls, source, radius.is_some(), strip)
            .map_err(|e| e.to_string())?;
        self.autoplay.push(voice);
        Ok(())
    }
    fn play_source(
        &self,
        handle: &OutputStreamHandle,
        controls: &Arc<VoiceControls>,
        source: ClipSource,
        spatial: bool,
        strip: PreparedStrip,
    ) -> Result<(), rodio::PlayError> {
        if self.effects {
            let echo = FieldEcho::new(
                source,
                self.wet.clone(),
                self.cutoff.clone(),
                self.echo_pool.clone(),
            );
            handle.play_raw(controls.apply_mixed(echo, spatial, strip))
        } else {
            // Preserve media whose channel count or sample rate changes between codec frames.
            let channels = source.channels();
            let rate = source.sample_rate();
            let steady =
                rodio::source::UniformSourceIterator::<_, f32>::new(source, channels, rate);
            handle.play_raw(controls.apply_mixed(steady, spatial, strip))
        }
    }
    /// Applies the runtime's listener mix to playing voices and starts this tick's cues.
    ///
    /// At most 128 voices play at once; returns the number of cues started.
    pub fn update_mix(&mut self, runtime: &crate::runtime::Runtime) -> usize {
        let paused = self.paused.load(Ordering::Relaxed);
        let mix = runtime.listener_mix();
        self.cutoff
            .store(mix.cutoff_hz.to_bits(), Ordering::Relaxed);
        self.set_echo(runtime.listener_echo);
        self.autoplay
            .retain(|voice| Arc::strong_count(&voice.controls) > 1);
        for voice in &mut self.autoplay {
            voice.controls.set_mix_paused(
                mix_at_listener(runtime, voice.sound, voice.gain, voice.radius, &mut voice.motion),
                paused,
            );
        }
        // A voice is busy until the output mixer drops its source. The active prefix lets us
        // update overlapping cues without retaining Rodio sinks with empty, still-running queues.
        let mut i = 0;
        while i < self.active_cues {
            let voice = &mut self.cue_voices[i];
            if Arc::strong_count(&voice.controls) == 1 {
                self.active_cues -= 1;
                self.cue_voices.swap(i, self.active_cues);
            } else {
                voice.stop_orphaned_loop(runtime);
                voice.controls.set_mix_paused(
                    mix_at_listener(runtime, voice.sound, voice.gain, voice.radius, &mut voice.motion),
                    paused,
                );
                i += 1;
            }
        }
        for index in 0..self.spawn_autoplay.len() {
            let entry = &mut self.spawn_autoplay[index];
            if let Some(id) = entry.start(runtime.active_scene()) {
                let (row, looping) = (entry.row, entry.looping);
                self.play_cue(runtime, row, id, 1., looping);
            }
        }
        let mut submitted = 0;
        for cue in &mix.cues {
            if self.autoplay.len() + self.active_cues >= MAX_VOICES {
                break;
            }
            if let Some(handle) = runtime.resolve(cue.sound)
                && self.play_cue(runtime, handle.slot(), cue.sound, cue.gain, false)
            {
                submitted += 1;
            }
        }
        submitted
    }

    fn play_cue(
        &mut self,
        runtime: &crate::runtime::Runtime,
        row: usize,
        id: Uuid,
        gain: f32,
        looping: bool,
    ) -> bool {
        if self.autoplay.len() + self.active_cues >= MAX_VOICES {
            return false;
        }
        let Some((source, volume, radius, strip)) = self.cues.get(&row) else {
            return false;
        };
        let Some(playback) = source.playback(looping) else {
            return false;
        };
        let Some((_, handle)) = self.output.as_ref() else {
            return false;
        };
        let voice = &mut self.cue_voices[self.active_cues];
        voice.sound = id;
        voice.gain = *volume * gain;
        voice.radius = *radius;
        voice.motion = None;
        voice.looping = looping;
        voice.controls.set_mix_paused(
            mix_at_listener(runtime, id, voice.gain, voice.radius, &mut voice.motion),
            self.paused.load(Ordering::Relaxed),
        );
        if self.play_source(
            handle,
            &self.cue_voices[self.active_cues].controls,
            playback,
            radius.is_some(),
            *strip,
        ).is_err() {
            return false;
        }
        self.active_cues += 1;
        true
    }
    pub(crate) fn set_echo(&self, wet: f32) {
        self.wet
            .store(wet.clamp(0., 1.).to_bits(), Ordering::Relaxed);
    }
    /// Pauses or resumes current and future voices, including cues on stepped ticks.
    pub fn paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        for voice in self.cue_voices[..self.active_cues]
            .iter()
            .chain(&self.autoplay)
        {
            voice.controls.paused.store(paused, Ordering::Relaxed);
        }
    }
}
fn clip_source<S: Source<Item = i16> + Send + 'static>(source: S, clip: &SoundClip) -> ClipSource {
    let start = clip.start.unwrap_or(0.);
    let source = source.skip_duration(Duration::from_secs_f64(start));
    let end = clip.breakpoint.or(clip.end);
    match end {
        Some(end) => Box::new(source.take_duration(Duration::from_secs_f64((end - start).max(0.)))),
        None => Box::new(source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_shot_controls_preserve_cursor_on_pause_and_release_after_playback() {
        let controls = Arc::new(VoiceControls::default());
        controls.set_mix(VoiceMix::centered(0.5, 1.));
        let samples = rodio::buffer::SamplesBuffer::new(1, 200, vec![0.8f32, 0.4, 0.2]);
        let mut voice = controls.apply(samples, false);
        assert_eq!(Arc::strong_count(&controls), 2);
        assert_eq!(voice.next(), Some(0.4));
        // Step into a paused scene without opening a device. Updating its listener
        // mix must not restart the voice or advance the sample cursor.
        let project = Project::new("Paused".into(), "empty").unwrap();
        let runtime = crate::runtime::Runtime::from_current_scene(&project).unwrap();
        let (mut scene, warnings) = SceneAudio::for_scene_with_pause(
            &project.scene, false, true, |_| panic!("Empty fixture has no clips"),
        );
        assert!(warnings.is_empty());
        scene.autoplay.push(CueVoice {
            controls: controls.clone(),
            gain: 1.,
            ..Default::default()
        });
        scene.update_mix(&runtime);
        assert!(controls.paused.load(Ordering::Relaxed));
        assert_eq!(voice.next(), Some(0.));
        scene.update_mix(&runtime);
        assert_eq!(voice.next(), Some(0.));
        scene.paused(false);
        assert!(!controls.paused.load(Ordering::Relaxed));
        drop(scene);
        controls.set_mix(VoiceMix::centered(1., 0.5));
        assert_eq!(voice.next(), Some(0.4));
        assert_eq!(voice.sample_rate(), 200);
        assert!((voice.next().unwrap() - 0.3).abs() < 0.00001);
        assert_eq!(voice.next(), Some(0.2));
        assert_eq!(voice.next(), Some(0.2));
        assert_eq!(voice.next(), None);
        drop(voice);
        assert_eq!(Arc::strong_count(&controls), 1);
    }
    #[test]
    fn field_echo_repeats_an_impulse_on_its_original_channel() {
        use rodio::buffer::SamplesBuffer;
        let wave = || {
            SamplesBuffer::new(2, 1000, {
                let mut data = vec![0i16; 64];
                data[0] = 16384;
                data
            })
        };
        let wet = Arc::new(AtomicU32::new(1f32.to_bits()));
        let out: Vec<f32> =
            FieldEcho::new(wave(), wet, Default::default(), Default::default()).collect();
        assert_eq!(out[0], 0.5);
        assert!(out[360] > 0.30);
        assert_eq!(out[361], 0.);
        assert!(out[720] > 0.09 && out[720] < out[360]);
        let dry: Vec<_> = FieldEcho::new(
            wave(),
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .collect();
        assert_eq!(dry.len(), 64);
        assert!(dry[1..].iter().all(|x| *x == 0.));
    }
    #[test]
    fn prepared_one_shots_restart_at_the_clip_start_and_stop_at_the_breakpoint() {
        let bytes: Arc<[u8]> = Arc::from(
            include_bytes!("../../../examples/nightwatch-harbour/assets/deck-step.wav").as_slice(),
        );
        let decode = || Decoder::new(Cursor::new(bytes.clone())).unwrap();
        let clip = SoundClip {
            start: Some(0.01),
            end: Some(0.20),
            breakpoint: Some(0.10),
            looping: true,
        };
        let expected: Vec<_> = clip_source(decode(), &clip).collect();
        let cue = CueSource::prepare(bytes.clone(), clip, decode());
        assert!(matches!(cue, CueSource::Samples(_)));
        assert!(!expected.is_empty());
        assert_eq!(cue.playback(false).unwrap().collect::<Vec<_>>(), expected);
        assert_eq!(cue.playback(false).unwrap().collect::<Vec<_>>(), expected);
    }
    #[test]
    fn short_and_streaming_loops_restart_at_the_authored_sample_without_silence() {
        let bytes: Arc<[u8]> = Arc::from(
            include_bytes!("../../../examples/nightwatch-harbour/assets/deck-step.wav").as_slice(),
        );
        let clip = SoundClip {
            start: Some(0.02),
            end: Some(0.07),
            breakpoint: None,
            looping: true,
        };
        let decode = || Decoder::new(Cursor::new(bytes.clone())).unwrap();
        let expected: Vec<_> = clip_source(decode(), &clip).collect();
        for sound in [
            CueSource::prepare(bytes.clone(), clip.clone(), decode()),
            CueSource::Stream {
                bytes: bytes.clone(),
                clip: clip.clone(),
            },
        ] {
            let actual: Vec<_> = sound
                .playback(true)
                .unwrap()
                .take(2 * expected.len())
                .collect();
            assert_eq!(&actual[..expected.len()], expected.as_slice());
            assert_eq!(&actual[expected.len()..], expected.as_slice());
        }
    }

    #[test]
    fn changing_pitch_preserves_stereo_phase_and_leaves_device_rate_fixed() {
        let controls = Arc::new(VoiceControls::default());
        controls.set_mix(VoiceMix::centered(1., 0.5));
        let samples = rodio::buffer::SamplesBuffer::new(2, 48000, vec![1., -1., 0.5, -0.5, 0., 0.]);
        let mut voice = controls.apply(samples, false);
        assert_eq!(voice.channels(), 2);
        assert_eq!(voice.sample_rate(), 48000);
        assert_eq!(voice.next(), Some(1.));
        controls.paused.store(true, Ordering::Relaxed);
        assert_eq!(voice.next(), Some(-1.));
        assert_eq!(voice.next(), Some(0.));
        assert_eq!(voice.next(), Some(0.));
        controls.set_mix(VoiceMix::centered(1., 1.));
        assert_eq!(voice.next(), Some(0.75));
        assert_eq!(voice.next(), Some(-0.75));
        assert_eq!(voice.next(), Some(0.25));
        assert_eq!(voice.next(), Some(-0.25));
    }

    #[test]
    fn missing_and_unreadable_clips_allow_game_to_continue() {
        let mut project = Project::new("Audio fallback".into(), "platformer-2d").unwrap();
        for (entity, path) in project
            .scene
            .entities
            .iter_mut()
            .zip(["assets/missing.wav", "assets/broken.wav"])
        {
            entity.sound = Some(crate::Sound2D {
                source: Some(path.into()),
                ..Default::default()
            });
        }
        let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
        let (_audio, warnings) = SceneAudio::start(&project, |path| {
            if path.ends_with("missing.wav") {
                Err("missing".into())
            } else {
                Ok(vec![0; 20])
            }
        });
        assert_eq!(warnings.len(), 2);
        runtime.step(
            1. / 60.,
            crate::runtime::Input {
                move_x: 1.,
                ..Default::default()
            },
        );
        assert!(runtime.snapshot().entities[0].transform.position[0] > -4.);
    }
}
