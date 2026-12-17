//! Measure output blocks reported by the default CPAL device while playing silence.
use rodio::cpal::{
    self, SampleFormat,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

struct Blocks {
    count: AtomicU64,
    min: AtomicU64,
    max: AtomicU64,
    gap: AtomicU64,
    errors: AtomicU64,
}

fn main() -> Result<(), Box<dyn Error>> {
    let seconds = std::env::args()
        .nth(1)
        .map_or(Ok(5), |value| value.parse::<u64>())?;
    if !(1..=30).contains(&seconds) {
        return Err("Probe duration must be between 1 and 30 seconds".into());
    }
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("No default audio output")?;
    let supported = device.default_output_config()?;
    let format = supported.sample_format();
    let unsigned_zero = match format {
        SampleFormat::U8 => vec![128],
        SampleFormat::U16 => (1u16 << 15).to_ne_bytes().to_vec(),
        SampleFormat::U32 => (1u32 << 31).to_ne_bytes().to_vec(),
        SampleFormat::U64 => (1u64 << 63).to_ne_bytes().to_vec(),
        _ => Vec::new(),
    };
    let config = supported.config();
    let channels = usize::from(config.channels);
    let blocks = Arc::new(Blocks {
        count: AtomicU64::new(0),
        min: AtomicU64::new(u64::MAX),
        max: AtomicU64::new(0),
        gap: AtomicU64::new(0),
        errors: AtomicU64::new(0),
    });
    let (samples, errors) = (blocks.clone(), blocks.clone());
    let mut previous = None::<Instant>;
    let stream = device.build_output_stream_raw(
        &config,
        format,
        move |data, _| {
            let now = Instant::now();
            if let Some(last) = previous.replace(now) {
                samples
                    .gap
                    .fetch_max(now.duration_since(last).as_micros() as u64, Relaxed);
            }
            let frames = (data.len() / channels) as u64;
            samples.min.fetch_min(frames, Relaxed);
            samples.max.fetch_max(frames, Relaxed);
            samples.count.fetch_add(1, Relaxed);
            if unsigned_zero.is_empty() {
                data.bytes_mut().fill(0);
            } else {
                for sample in data.bytes_mut().chunks_exact_mut(unsigned_zero.len()) {
                    sample.copy_from_slice(&unsigned_zero);
                }
            }
        },
        move |_| {
            errors.errors.fetch_add(1, Relaxed);
        },
        None,
    )?;
    stream.play()?;
    std::thread::sleep(Duration::from_secs(seconds));
    drop(stream);
    let callbacks = blocks.count.load(Relaxed);
    if callbacks == 0 {
        return Err("The output stream delivered no audio blocks".into());
    }
    println!(
        "{}: {} Hz, {} channels, {format:?}, {seconds} s",
        device.name()?,
        config.sample_rate.0,
        channels
    );
    println!(
        "{callbacks} callbacks, {}..={} frames per block, longest callback interval {} us, {} stream errors",
        blocks.min.load(Relaxed),
        blocks.max.load(Relaxed),
        blocks.gap.load(Relaxed),
        blocks.errors.load(Relaxed)
    );
    Ok(())
}
