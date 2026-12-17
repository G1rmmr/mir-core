//! Launch each profile as a separate process when measuring its peak working set.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_engine::{
    Project,
    package::{
        GamePackage, MAX_PACKAGE_BYTES, PLAYER_TILE_ARCHIVE, native_tile_data, read_native_game,
    },
    render::{Renderer, View},
    runtime::{Input, Runtime, exposure_trace},
    texture::TextureAsset,
    tilemap::{Layer, Tile},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

const CHUNKS: i16 = 32;
const SIDE: i16 = 16;
const FRAMES: usize = 128;

fn fixture(folder: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut project = Project::new("Large tile map".into(), "empty")?;
    project.settings.two_dimensional = true;
    let mut package = GamePackage::new(project);
    let mut seed = 0x21fb_c997u32;
    let mut pixels = vec![0; 512 * 512 * 3];
    for chunk in 0..CHUNKS {
        for pixel in &mut pixels {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *pixel = seed as u8;
        }
        let mut image = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut image, 512, 512);
            encoder.set_color(png::ColorType::Rgb);
            encoder.write_header()?.write_image_data(&pixels)?;
        }
        let id = Uuid::from_u128((chunk + 1) as u128);
        let asset = TextureAsset::from_png(format!("chunk-{chunk}.png"), &image)?;
        package.project.textures.insert(id, asset);
        package.textures.insert(id, STANDARD.encode(image));
        for x in 0..SIDE {
            for y in 0..SIDE {
                package.project.scene.tiles.push(Tile {
                    cell: [chunk * SIDE + x, y],
                    layer: Layer::Ground,
                    texture: Some(id),
                    region: None,
                });
            }
        }
    }
    fs::create_dir_all(folder)?;
    fs::write(folder.join("game.json"), package.to_json()?)?;
    let archive = native_tile_data(PLAYER_TILE_ARCHIVE.as_bytes(), &package)?
        .ok_or("Missing tile archive")?;
    fs::write(folder.join("game.mir"), archive)?;
    println!(
        "{} tiles, {CHUNKS} chunks, {} textures",
        package.project.scene.tiles.len(),
        package.textures.len()
    );
    Ok(())
}

fn load(path: &Path) -> Result<GamePackage, Box<dyn std::error::Error>> {
    let mut file = File::open(path)?;
    if let Some(game) = read_native_game(&mut file)? {
        return Ok(game);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut json = Vec::new();
    file.take(MAX_PACKAGE_BYTES as u64 + 1)
        .read_to_end(&mut json)?;
    Ok(GamePackage::from_json(&json)?)
}

fn measure(path: &Path, streamed: bool) -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let game = load(path)?;
    let open = start.elapsed();
    let reads_at_open = game.archived_texture_reads();
    let mut runtime = Runtime::new(&game.project)?;
    let (bounds, mut view) = (
        (320, 180),
        View {
            zoom: 2.,
            grid: false,
            ..Default::default()
        },
    );
    let mut renderer = pollster::block_on(Renderer::offscreen(bounds.0, bounds.1))?;
    let start = Instant::now();
    if streamed {
        renderer.load_streamed_textures(&game)?;
    } else {
        renderer.load_textures(&game)?;
    }
    let preload = start.elapsed();
    let mut presentation = mir_engine::runtime::PresentationFrame::default();
    let mut signature = Sha256::new();
    let mut timings = Vec::with_capacity(FRAMES);
    for frame in 0..FRAMES {
        let pair = (frame / 2 % 16) as i16;
        let chunk = if frame % 2 == 0 {
            pair
        } else {
            CHUNKS - 1 - pair
        };
        let offset = [8., 15.75, 16.25, 0.25][frame / 32];
        view.center = [f32::from(chunk * SIDE) + offset, 8., 0.];
        let start = Instant::now();
        runtime.step(1. / 60., Input::default());
        renderer.render(presentation.update_mut(&runtime, &view), &view, None)?;
        let pixels = renderer.pixels()?;
        timings.push(start.elapsed());
        signature.update(&pixels);
        signature.update(serde_json::to_vec(&exposure_trace::Tick::capture(
            &runtime,
            frame + 1,
        ))?);
    }
    let ms = |time: Duration| time.as_secs_f64() * 1000.;
    let first = timings.remove(0);
    timings.sort_unstable();
    println!(
        "{}: file open {:.2} ms, renderer preload {:.2} ms, first frame {:.2} ms, cut p95 {:.2} ms, cut max {:.2} ms",
        renderer.adapter_name,
        ms(open),
        ms(preload),
        ms(first),
        ms(timings[timings.len() * 95 / 100]),
        ms(*timings.last().unwrap())
    );
    println!(
        "Disk tile reads at open {reads_at_open:?}, after replay {:?}",
        game.archived_texture_reads()
    );
    println!("{:?}", renderer.tile_stream_metrics());
    println!("Replay SHA-256 {}", hex::encode(signature.finalize()));
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [mode, path] if mode == "fixture" => fixture(Path::new(path)),
        [mode, path] if mode == "eager" || mode == "stream" => {
            measure(Path::new(path), mode == "stream")
        }
        _ => Err("Usage: tile_stream fixture <directory> | [eager|stream] <game path>".into()),
    }
}
