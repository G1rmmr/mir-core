//! Resident clips share a persistent Rodio input per native sample format.
//! The decoder-backed player handles long recordings and changing channel layouts.
use super::{
    CueSource, CueVoice, EchoPool, FieldEcho, MAX_VOICES, SceneAudio, SpawnAutoplay, clip_source,
    mix_at_listener,
    voice::{VoiceMix, output_channels},
};
use crate::{
    Project, Scene, SoundClip,
    runtime::{Diagnostic, Runtime},
};
use rodio::{Decoder, OutputStream, Source};
use std::{
    collections::BTreeMap,
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Format {
    rate: u32,
    channels: u16,
}

struct Clip {
    format: Format,
    samples: Arc<oddio::Frames<i16>>,
}

impl Clip {
    fn load(bytes: Vec<u8>, clip: &SoundClip) -> Option<Self> {
        let decoder = Decoder::new(Cursor::new(bytes)).ok()?;
        let mut source = clip_source(decoder, clip);
        let format = Format {
            channels: source.channels(),
            rate: source.sample_rate(),
        };
        if !(1..=8).contains(&format.channels) || format.rate == 0 {
            return None;
        }
        let mut samples = Vec::new();
        loop {
            if source.channels() != format.channels || source.sample_rate() != format.rate {
                return None;
            }
            let Some(sample) = source.next() else { break };
            if samples.len() == CueSource::MAX_SAMPLES {
                return None;
            }
            samples.push(sample);
        }
        if samples.is_empty() || samples.len() % usize::from(format.channels) != 0 {
            return None;
        }
        Some(Self {
            format,
            samples: oddio::Frames::from_iter(format.rate, samples),
        })
    }
}

struct Pcm {
    clip: Arc<Clip>,
    offset: usize,
    looping: bool,
}

impl Iterator for Pcm {
    type Item = i16;
    fn next(&mut self) -> Option<i16> {
        if self.offset == self.clip.samples.len() && self.looping {
            self.offset = 0;
        }
        let sample = *self.clip.samples.get(self.offset)?;
        self.offset += 1;
        Some(sample)
    }
}

impl Source for Pcm {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.clip.format.channels
    }
    fn sample_rate(&self) -> u32 {
        self.clip.format.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

enum Signal {
    Dry(Pcm),
    Filtered(FieldEcho<Pcm>),
}

impl Iterator for Signal {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        match self {
            Self::Dry(source) => source.next().map(|v| f32::from(v) / 32768.),
            Self::Filtered(source) => source.next(),
        }
    }
}
impl Source for Signal {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        match self {
            Self::Dry(s) => s.channels(),
            Self::Filtered(s) => s.channels(),
        }
    }
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Dry(s) => s.sample_rate(),
            Self::Filtered(s) => s.sample_rate(),
        }
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

type Voices = Arc<Mutex<Vec<super::voice::VoiceSource<Signal>>>>;

struct Bus {
    format: Format,
    voices: Voices,
    mixed_frames: Arc<AtomicU64>,
    epoch: Arc<AtomicU64>,
    block_epoch: u64,
    block: [f32; 256],
    offset: usize,
    length: usize,
}

struct VoiceBlock<'a> {
    voices: &'a mut Vec<super::voice::VoiceSource<Signal>>,
    mixed: usize,
}

impl oddio::Signal for VoiceBlock<'_> {
    type Frame = f32;

    fn sample(&mut self, _: f32, output: &mut [f32]) {
        output.fill(0.);
        self.voices.retain_mut(|voice| {
            for (index, sample) in output.iter_mut().enumerate() {
                let Some(value) = voice.next() else { return false };
                *sample += value;
                self.mixed = self.mixed.max(index + 1);
            }
            true
        });
    }
}

impl Bus {
    fn new(
        format: Format,
        voices: Voices,
        mixed_frames: Arc<AtomicU64>,
        epoch: Arc<AtomicU64>,
    ) -> Self {
        let block_epoch = epoch.load(Ordering::Acquire);
        Self {
            format,
            voices,
            mixed_frames,
            epoch,
            block_epoch,
            block: [0.; 256],
            offset: 0,
            length: 0,
        }
    }
}

impl Iterator for Bus {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let channels = usize::from(self.format.channels);
        if self.offset % channels == 0 {
            let epoch = self.epoch.load(Ordering::Acquire);
            if epoch != self.block_epoch {
                self.block_epoch = epoch;
                self.offset = self.length;
            }
        }
        if self.offset == self.length {
            self.length = 32 * channels;
            self.offset = 0;
            let mixed = {
                let mut voices = self.voices.lock().unwrap();
                let mut source = VoiceBlock { voices: &mut voices, mixed: 0 };
                oddio::run(&mut source, self.format.rate, &mut self.block[..self.length]);
                source.mixed
            };
            if mixed != 0 {
                self.mixed_frames
                    .fetch_add((mixed / channels) as u64, Ordering::Relaxed);
            }
        }
        let sample = self.block[self.offset];
        self.offset += 1;
        Some(sample)
    }
}
impl Source for Bus {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.format.channels
    }
    fn sample_rate(&self) -> u32 {
        self.format.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

struct Track {
    strip: crate::audio_mix::PreparedStrip,
    clip: Arc<Clip>,
    gain: f32,
    radius: Option<f32>,
    autoplay: bool,
    looping: bool,
}

impl Track {
    fn output_format(&self) -> Format {
        Format {
            channels: output_channels(self.clip.format.channels, self.radius.is_some()),
            ..self.clip.format
        }
    }
}

struct SceneClips {
    tracks: BTreeMap<usize, Track>,
    spawn_autoplay: Vec<SpawnAutoplay>,
    effects: bool,
}

struct Mixer {
    #[cfg(not(feature = "render-allocation-audit"))]
    _output: Option<OutputStream>,
    #[cfg(feature = "render-allocation-audit")]
    output: Option<(OutputStream, rodio::OutputStreamHandle)>,
    buses: BTreeMap<Format, Voices>,
    wet: Arc<AtomicU32>,
    cutoff: Arc<AtomicU32>,
    echo: EchoPool,
    slots: Vec<CueVoice>,
    active: usize,
    mixed: Arc<AtomicU64>,
    epoch: Arc<AtomicU64>,
}

impl Mixer {
    fn stop(&mut self) {
        for voices in self.buses.values() {
            voices.lock().unwrap().clear();
        }
        self.epoch.fetch_add(1, Ordering::Release);
        self.active = 0;
        self.wet.store(0, Ordering::Relaxed);
        self.cutoff.store(0, Ordering::Relaxed);
    }

    fn play(
        &mut self,
        id: Uuid,
        track: &Track,
        effects: bool,
        looping: bool,
        gain: f32,
        mix: VoiceMix,
    ) -> bool {
        if self.active == self.slots.len() {
            return false;
        }
        let slot = &mut self.slots[self.active];
        slot.sound = id;
        slot.gain = gain;
        slot.radius = track.radius;
        slot.motion = None;
        slot.looping = looping;
        slot.controls.set_mix(mix);
        let source = Pcm {
            clip: track.clip.clone(),
            offset: 0,
            looping,
        };
        let signal = if effects {
            Signal::Filtered(FieldEcho::new(
                source,
                self.wet.clone(),
                self.cutoff.clone(),
                self.echo.clone(),
            ))
        } else {
            Signal::Dry(source)
        };
        let voice = slot.controls.apply_mixed(signal, track.radius.is_some(), track.strip);
        self.buses[&track.output_format()].lock().unwrap().push(voice);
        self.active += 1;
        true
    }
}

/// Audio playback for an exported game.
///
/// Scenes prepared at load play clips decoded once into memory; other scenes fall back to the
/// decoder-backed player when entered.
pub struct GameAudio {
    scenes: BTreeMap<Uuid, SceneClips>,
    // A restored checkpoint can already have live instances, with non-nil IDs.
    decoder_authored_rows: BTreeMap<Uuid, usize>,
    mixer: Mixer,
    decoder_player: Option<SceneAudio>,
    script_sounds: bool,
    #[cfg(feature = "render-allocation-audit")]
    decoder_shutdown_failed: bool,
    #[cfg(feature = "render-allocation-audit")]
    shutdown: Option<Result<(), &'static str>>,
}

#[cfg(feature = "render-allocation-audit")]
fn release_output(output: Option<(OutputStream, rodio::OutputStreamHandle)>) -> bool {
    let Some((stream, handle)) = output else { return true };
    // Do not hold a bus lock while CPAL stops the render callback. Rodio 0.20's
    // handle is weak. Its empty source must fail before queueing anything once
    // both the stream and the device callback have released the mixer.
    drop(stream);
    matches!(
        handle.play_raw(rodio::source::Empty::<f32>::new()),
        Err(rodio::PlayError::NoDevice)
    )
}

#[cfg(feature = "render-allocation-audit")]
fn release_decoder(player: Option<SceneAudio>) -> bool {
    let Some(mut player) = player else { return true };
    release_output(player.output.take())
        && player.autoplay.iter_mut().chain(&mut player.cue_voices)
            .all(|voice| Arc::get_mut(&mut voice.controls).is_some())
}

impl GameAudio {
    /// Decodes the clips of every scene's autoplay and cue-targeted sounds, reading files with
    /// `read`, and opens the default output device when any scene has such clips.
    ///
    /// A scene is left to the decoder-backed player when a clip fails to load, when it
    /// autoplays more than 128 (`MAX_VOICES`) sounds, when its echo effects exceed the resident
    /// delay budget, or when no output device opens.
    pub fn new(project: &Project, read: impl FnMut(&str) -> Result<Vec<u8>, String>) -> Self {
        Self::prepare(project, read, true)
    }

    fn prepare(
        project: &Project,
        mut read: impl FnMut(&str) -> Result<Vec<u8>, String>,
        open_device: bool,
    ) -> Self {
        let mut scenes = BTreeMap::new();
        let mut clips: BTreeMap<String, Vec<(SoundClip, Option<Arc<Clip>>)>> = BTreeMap::new();
        let script_sounds = super::project_script_sounds(project);
        for scene in project.scenes() {
            let targets = super::cue_targets(scene, script_sounds);
            let mut tracks = BTreeMap::new();
            let mut spawn_autoplay = Vec::new();
            let mut ready = true;
            let rows = scene.entities.iter().chain(super::prefab_rows(project));
            for (row, entity) in rows.enumerate() {
                let Some(sound) = &entity.sound else { continue };
                let Some(path) = sound.source.as_deref() else {
                    continue;
                };
                let reserved = row >= scene.entities.len();
                let targeted = if reserved { script_sounds } else { targets.contains(&entity.id) };
                if !sound.autoplay && !targeted {
                    continue;
                }
                let variants = clips.entry(path.to_owned()).or_default();
                let clip = if let Some((_, clip)) = variants.iter().find(|(c, _)| c == &sound.clip)
                {
                    clip.clone()
                } else {
                    let clip = read(path)
                        .ok()
                        .and_then(|bytes| Clip::load(bytes, &sound.clip))
                        .map(Arc::new);
                    variants.push((sound.clip.clone(), clip.clone()));
                    clip
                };
                let Some(clip) = clip else {
                    ready = false;
                    break;
                };
                let looping = sound.clip.looping && sound.clip.breakpoint.is_none();
                if reserved && sound.autoplay {
                    spawn_autoplay.push(SpawnAutoplay { row, live: Uuid::nil(), looping });
                }
                tracks.insert(
                    row,
                    Track {
                        strip: crate::audio_mix::PreparedStrip::new(
                            scene.audio_mix.strip(sound.bus), clip.format.rate,
                        ),
                        clip,
                        gain: sound.volume,
                        radius: sound.radius,
                        autoplay: sound.autoplay && !reserved,
                        looping,
                    },
                );
            }
            if ready && tracks.values().filter(|track| track.autoplay).count() <= MAX_VOICES {
                let effects = scene
                    .entities
                    .iter()
                    .any(|entity| entity.physics_field.is_some() || entity.audio_volume.is_some());
                // Above the resident delay-line budget, preserve the decoder-backed mixer.
                if !effects
                    || tracks.values().all(|track| {
                        let format = track.clip.format;
                        u64::from(format.rate) * u64::from(format.channels) <= 384_000
                    })
                {
                    scenes.insert(scene.id, SceneClips { tracks, spawn_autoplay, effects });
                }
            }
        }
        let mut buses = BTreeMap::new();
        let mut delay_samples = 0;
        let mut echo_channels = 0;
        for scene in scenes.values() {
            for track in scene.tracks.values() {
                let format = track.clip.format;
                buses
                    .entry(track.output_format())
                    .or_insert_with(|| Arc::new(Mutex::new(Vec::with_capacity(MAX_VOICES))));
                if scene.effects {
                    delay_samples = delay_samples.max(
                        (format.rate as usize * 180 / 1000).max(1) * usize::from(format.channels),
                    );
                    echo_channels = echo_channels.max(format.channels);
                }
            }
        }
        // A native mutex may allocate its backing storage on first lock.
        // Initialize each format before either playback thread can use it.
        for voices in buses.values() {
            drop(voices.lock().unwrap());
        }
        let mixed = Arc::new(AtomicU64::new(0));
        let epoch = Arc::new(AtomicU64::new(0));
        let output = (open_device && !buses.is_empty())
            .then(|| OutputStream::try_default().ok())
            .flatten()
            .and_then(|(stream, handle)| {
                for (&format, voices) in &buses {
                    handle
                        .play_raw(Bus::new(
                            format,
                            voices.clone(),
                            mixed.clone(),
                            epoch.clone(),
                        ))
                        .ok()?;
                }
                #[cfg(feature = "render-allocation-audit")]
                let stream = (stream, handle);
                Some(stream)
            });
        if open_device && output.is_none() {
            scenes.retain(|_, scene| scene.tracks.is_empty());
            buses.clear();
        }
        let echo = EchoPool::default();
        let mut slots = Vec::new();
        if !buses.is_empty() {
            slots.resize_with(MAX_VOICES, CueVoice::default);
            if delay_samples > 0 {
                for _ in 0..MAX_VOICES {
                    echo.prepare_resident(delay_samples, echo_channels);
                }
            }
        }
        let decoder_authored_rows = project.scenes()
            .filter(|scene| !scenes.contains_key(&scene.id))
            .map(|scene| (scene.id, scene.entities.len()))
            .collect();
        Self {
            scenes,
            decoder_authored_rows,
            decoder_player: None,
            script_sounds,
            #[cfg(feature = "render-allocation-audit")]
            decoder_shutdown_failed: false,
            #[cfg(feature = "render-allocation-audit")]
            shutdown: None,
            mixer: Mixer {
                #[cfg(not(feature = "render-allocation-audit"))]
                _output: output,
                #[cfg(feature = "render-allocation-audit")]
                output,
                buses,
                wet: Default::default(),
                cutoff: Default::default(),
                echo,
                slots,
                active: 0,
                mixed,
                epoch,
            },
        }
    }

    /// Stops every playing voice and starts the autoplay sounds of `scene`.
    ///
    /// Returns load warnings from the decoder-backed player for scenes not prepared at load.
    pub fn enter(
        &mut self,
        scene: &Scene,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> Vec<Diagnostic> {
        self.enter_world(scene, read, false)
    }

    /// Resume ambient loops from a saved world and suppress entry one-shots.
    pub fn enter_restored(
        &mut self,
        scene: &Scene,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
    ) -> Vec<Diagnostic> {
        self.enter_world(scene, read, true)
    }

    fn enter_world(
        &mut self,
        scene: &Scene,
        read: impl FnMut(&str) -> Result<Vec<u8>, String>,
        resuming: bool,
    ) -> Vec<Diagnostic> {
        #[cfg(feature = "render-allocation-audit")]
        if self.shutdown.is_some() {
            return Vec::new();
        }
        self.mixer.stop();
        #[cfg(feature = "render-allocation-audit")]
        {
            // Keep the next scene playable even if a previous decoder outlived
            // its stream. The audit must remember that gap until shutdown.
            self.decoder_shutdown_failed |= !release_decoder(self.decoder_player.take());
        }
        #[cfg(not(feature = "render-allocation-audit"))]
        {
            self.decoder_player = None;
        }
        let Some(prepared) = self.scenes.get_mut(&scene.id) else {
            let authored = self.decoder_authored_rows.get(&scene.id).copied()
                .unwrap_or(scene.entities.len());
            let (player, warnings) = SceneAudio::prepare(
                scene, authored, std::iter::empty(), self.script_sounds, false, resuming, read,
            );
            self.decoder_player = Some(player);
            return warnings;
        };
        for entry in &mut prepared.spawn_autoplay {
            entry.live = Uuid::nil();
            if resuming {
                entry.resume(scene);
            }
        }
        for (row, entity) in scene.entities.iter().enumerate() {
            if let Some(track) = prepared
                .tracks
                .get(&row)
                .filter(|track| track.autoplay && (!resuming || track.looping))
            {
                self.mixer.play(
                    entity.id,
                    track,
                    prepared.effects,
                    track.looping,
                    track.gain,
                    VoiceMix::centered(track.gain, 1.),
                );
            }
        }
        Vec::new()
    }

    /// Updates playing voices from the runtime's listener and starts the sound cues of the
    /// current tick. Returns the number of cues started.
    pub fn update_mix(&mut self, runtime: &Runtime) -> usize {
        #[cfg(feature = "render-allocation-audit")]
        if self.shutdown.is_some() {
            return 0;
        }
        if let Some(player) = self.decoder_player.as_mut() {
            return player.update_mix(runtime);
        }
        let Some(scene) = self.scenes.get_mut(&runtime.active_scene().id) else {
            return 0;
        };
        let mix = runtime.listener_mix();
        let mixer = &mut self.mixer;
        mixer.wet.store(
            runtime.listener_echo.clamp(0., 1.).to_bits(),
            Ordering::Relaxed,
        );
        mixer
            .cutoff
            .store(mix.cutoff_hz.to_bits(), Ordering::Relaxed);
        let mut index = 0;
        while index < mixer.active {
            let voice = &mut mixer.slots[index];
            if Arc::strong_count(&voice.controls) == 1 {
                mixer.active -= 1;
                mixer.slots.swap(index, mixer.active);
            } else {
                voice.stop_orphaned_loop(runtime);
                voice.controls.set_mix(mix_at_listener(runtime, voice.sound, voice.gain, voice.radius, &mut voice.motion));
                index += 1;
            }
        }
        for entry in &mut scene.spawn_autoplay {
            if let Some(id) = entry.start(runtime.active_scene()) {
                let track = &scene.tracks[&entry.row];
                mixer.play(
                    id,
                    track,
                    scene.effects,
                    entry.looping,
                    track.gain,
                    mix_at_listener(runtime, id, track.gain, track.radius, &mut None),
                );
            }
        }
        let mut submitted = 0;
        for cue in &mix.cues {
            if let Some(handle) = runtime.resolve(cue.sound)
                && let Some(track) = scene.tracks.get(&handle.slot())
            {
                let gain = cue.gain * track.gain;
                submitted += usize::from(mixer.play(
                    cue.sound,
                    track,
                    scene.effects,
                    false,
                    gain,
                    mix_at_listener(runtime, cue.sound, gain, track.radius, &mut None),
                ));
            }
        }
        submitted
    }

    /// Permanently closes both output streams and checks that their callbacks
    /// released the mixer and its sources. Call on the game thread before ending
    /// an allocation audit. A surviving callback, including a decoder from a
    /// previous scene, makes the audit incomplete.
    ///
    /// Further scene entries and mix updates are inert. Repeated calls return the
    /// original result. The final [mixed frame count](Self::mixed_frames) is retained.
    #[cfg(feature = "render-allocation-audit")]
    pub fn shutdown(&mut self) -> Result<(), &'static str> {
        if let Some(result) = self.shutdown {
            return result;
        }
        let resident = release_output(self.mixer.output.take());
        let decoded = release_decoder(self.decoder_player.take());
        // Every resident Bus holds the counter and each decoder source holds its
        // voice controls. Check ownership after closing *both* streams, even on error.
        let result = if !resident || Arc::get_mut(&mut self.mixer.mixed).is_none() {
            Err("Resident audio callback survived stream shutdown")
        } else if !decoded || self.decoder_shutdown_failed {
            Err("Decoder audio callback survived stream shutdown")
        } else {
            self.mixer.stop();
            Ok(())
        };
        self.shutdown = Some(result);
        result
    }

    /// Returns the number of PCM frames the resident output buses have mixed from playing
    /// voices so far, summed over buses. The decoder-backed player is not counted.
    pub fn mixed_frames(&self) -> u64 {
        self.mixer.mixed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "render-allocation-audit")]
    #[test]
    fn shutdown_preserves_frames_and_rejects_surviving_audio_sources() {
        let project = Project::new("Silent".into(), "empty").unwrap();
        let prepare = || GameAudio::prepare(&project, |_| unreachable!(), false);
        let mut audio = prepare();
        audio.mixer.mixed.store(32, Ordering::Relaxed);
        assert_eq!(audio.shutdown(), Ok(()));
        assert_eq!(audio.shutdown(), Ok(()));
        assert_eq!(audio.mixed_frames(), 32);
        let mut resident = prepare();
        let bus = Bus::new(
            Format { rate: 48000, channels: 2 },
            Default::default(),
            resident.mixer.mixed.clone(),
            resident.mixer.epoch.clone(),
        );
        let error = resident.shutdown().unwrap_err();
        assert!(error.contains("Resident"));
        drop(bus);
        assert_eq!(resident.shutdown(), Err(error));
        let mut decoded = prepare();
        let mut scene = SceneAudio::default();
        scene.autoplay.push(CueVoice::default());
        let controls = scene.autoplay[0].controls.clone();
        decoded.decoder_player = Some(scene);
        assert!(decoded.shutdown().unwrap_err().contains("Decoder"));
        assert_eq!(Arc::strong_count(&controls), 1);
    }

    #[cfg(feature = "render-allocation-audit")]
    #[test]
    fn decoder_shutdown_failure_survives_later_scene_changes_without_stopping_playback() {
        let project = Project::new("Silent".into(), "empty").unwrap();
        let mut audio = GameAudio::prepare(&project, |_| unreachable!(), false);
        let mut scene = SceneAudio::default();
        scene.cue_voices.push(CueVoice::default());
        let controls = scene.cue_voices[0].controls.clone();
        audio.decoder_player = Some(scene);
        // Force two subsequent decoder-backed entries, including one successful release.
        audio.scenes.clear();
        for _ in 0..2 {
            assert!(audio.enter(&project.scene, |_| unreachable!()).is_empty());
            assert!(audio.decoder_player.is_some());
        }
        drop(controls);
        assert!(audio.shutdown().unwrap_err().contains("Decoder"));
        assert!(audio.decoder_player.is_none());
        assert!(audio.enter(&project.scene, |_| unreachable!()).is_empty());
        assert!(audio.decoder_player.is_none());
    }

    #[test]
    fn resident_first_play_and_restored_loops_do_not_allocate() {
        let mut project = Project::new("Sample".into(), "starter-2d").unwrap();
        let mut sound = crate::Sound2D { source: Some("test.wav".into()), ..Default::default() };
        sound.clip.looping = true;
        project.scene.entities[0].sound = Some(sound);
        let mut reads = 0;
        let mut audio = GameAudio::prepare(&project, |_| {
            reads += 1;
            // Two stereo frames at 48 kHz, with opposite channel signs.
            Ok(b"RIFF\x2c\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x08\0\0\0\0\x20\0\xe0\0\x40\0\xc0".to_vec())
        }, false);
        assert_eq!(reads, 1);
        let (&format, voices) = audio.mixer.buses.iter().next().unwrap();
        let mut bus = Bus::new(format, voices.clone(), audio.mixer.mixed.clone(), audio.mixer.epoch.clone());
        for resume in [false, true, true] {
            let sample = allocation_counter::measure(|| {
                let warnings = audio.enter_world(&project.scene, |_| unreachable!(), resume);
                assert!(warnings.is_empty());
                assert_eq!(audio.mixer.active, 1);
                assert!(bus.next().unwrap() > 0.);
                assert!(bus.next().unwrap() < 0.);
            });
            assert_eq!(sample.bytes_total, 0, "resume={resume}");
            assert_eq!(sample.count_total, 0);
        }
    }

    #[test]
    fn resident_bus_loops_stereo_and_discards_old_scene_at_a_channel_boundary() {
        let format = Format {
            rate: 8000,
            channels: 2,
        };
        let voices = Arc::new(Mutex::new(Vec::with_capacity(MAX_VOICES)));
        let mixed = Arc::new(AtomicU64::new(0));
        let epoch = Arc::new(AtomicU64::new(0));
        let mut mixer = Mixer {
            #[cfg(not(feature = "render-allocation-audit"))]
            _output: None,
            #[cfg(feature = "render-allocation-audit")]
            output: None,
            buses: [(format, voices.clone())].into(),
            wet: Default::default(),
            cutoff: Default::default(),
            echo: EchoPool::default(),
            slots: (0..MAX_VOICES).map(|_| CueVoice::default()).collect(),
            active: 0,
            mixed: mixed.clone(),
            epoch: epoch.clone(),
        };
        let mut bus = Bus::new(format, voices, mixed, epoch);
        let track = Track {
            strip: Default::default(),
            clip: Arc::new(Clip {
                format,
                samples: oddio::Frames::from_slice(format.rate, &[8192, -8192, 16384, -16384]),
            }),
            gain: 1.,
            radius: None,
            autoplay: true,
            looping: true,
        };
        let id = Uuid::nil();
        assert!(mixer.play(id, &track, false, true, 1., VoiceMix::centered(1., 1.)));
        for expected in [0.25, -0.25, 0.5, -0.5, 0.25] {
            assert_eq!(bus.next(), Some(expected));
        }
        mixer.stop();
        assert_eq!(bus.next(), Some(-0.25));
        assert_eq!(bus.next(), Some(0.));
        assert_eq!(bus.next(), Some(0.));
        mixer.stop();
        assert!(mixer.play(id, &track, false, false, 0.5, VoiceMix::centered(0.5, 1.)));
        for expected in [0.125, -0.125, 0.25, -0.25, 0., 0.] {
            assert_eq!(bus.next(), Some(expected));
        }
        mixer.stop();
        let filtered = Track {
            strip: crate::audio_mix::PreparedStrip::new(
                &crate::audio_mix::Strip {
                    gain: 0.5,
                    mute: false,
                    effects: vec![crate::audio_mix::Effect::LowPass { hz: 400. }],
                },
                format.rate,
            ),
            ..track
        };
        assert!(mixer.play(id, &filtered, false, false, 1., VoiceMix::centered(1., 1.)));
        let first = bus.next().unwrap();
        assert!(first > 0. && first < 0.125, "filtered first channel: {first}");
        assert!((first + bus.next().unwrap()).abs() < 0.0001);
        mixer.stop();
        let spatial_mono = Track {
            clip: Arc::new(Clip {
                format: Format { channels: 1, ..format },
                samples: oddio::Frames::from_slice(format.rate, &[8192, 16384]),
            }),
            radius: Some(10.),
            ..track
        };
        let right = VoiceMix { volume: 1., speed: 1., pan: 0.5 };
        assert!(mixer.play(id, &spatial_mono, false, false, 1., right));
        for expected in [0.125, 0.25, 0.25, 0.5, 0., 0.] {
            assert_eq!(bus.next(), Some(expected));
        }

        // Exercise the same resident mixer without an output device. Two reserved
        // instances share the asset, but only the live instance should play.
        let project = crate::runtime::spawn::script_tests::audible_shooter();
        let mut runtime = Runtime::new(&project).unwrap();
        let mut audio = GameAudio::prepare(&project, |path| {
            assert_eq!(path, "assets/deck-step.wav");
            Ok(include_bytes!("../../../../examples/nightwatch-harbour/assets/deck-step.wav").to_vec())
        }, false);
        assert!(audio.enter(runtime.active_scene(), |_| panic!("Expected resident clips")).is_empty());
        let tick = |runtime: &mut Runtime, audio: &mut GameAudio, jump| {
            runtime.step(1. / 60., crate::runtime::Input { jump, ..Default::default() });
            audio.update_mix(runtime)
        };
        let row = project.scene.entities.len();
        let mut previous = Uuid::nil();
        for _ in 0..2 {
            assert_eq!(tick(&mut runtime, &mut audio, true), 0);
            assert_eq!(audio.mixer.active, 0);
            assert_eq!(tick(&mut runtime, &mut audio, false), 1);
            let root = runtime.active_scene().entities[row].id;
            let child = runtime.active_scene().entities[row + 1].id;
            assert_ne!(root, previous);
            previous = root;
            assert_eq!(audio.mixer.active, 2);
            assert_eq!(audio.mixer.slots[0].sound, child);
            assert_eq!(audio.mixer.slots[1].sound, root);
            let bus = audio.mixer.buses.values().next().unwrap().clone();
            {
                let mut voices = bus.lock().unwrap();
                assert_eq!(voices.len(), 2);
                for voice in voices.iter_mut() {
                    assert!(voice.by_ref().take(8192).any(|s| s.abs() > 0.00001));
                }
                // Drain the one-shot. The looping child remains active.
                assert!(voices[1].by_ref().take(CueSource::MAX_SAMPLES + 1).count() <= CueSource::MAX_SAMPLES);
                voices.pop();
            }
            for _ in 0..9 {
                assert_eq!(tick(&mut runtime, &mut audio, false), 0);
                assert_eq!(audio.mixer.active, 1);
            }
            assert_eq!(tick(&mut runtime, &mut audio, false), 0);
            let mut voices = bus.lock().unwrap();
            assert!(voices[0].by_ref().take(9).count() < 9);
            voices.clear();
        }
    }
}
