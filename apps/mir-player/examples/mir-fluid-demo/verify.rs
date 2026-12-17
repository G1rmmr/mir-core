use super::native;
use mir_engine::render::{
    Renderer,
    fluid::{GRID, SmokeDoor, SmokeRoom},
};
use std::{path::Path, time::Instant};

// The floor plan's closed handle starts on (128, 90.5). Drive the same
// window-coordinate input as a human, including the pick and release.
fn cursor_on_arc(door: &mut SmokeDoor, viewport: [u32; 2], angle: f32) {
    let scale = (viewport[0] as f32 / GRID[0] as f32).min(viewport[1] as f32 / GRID[1] as f32);
    let pixel = [
        35.5 * angle.sin() * scale + viewport[0] as f32 * 0.5,
        (55.0 + 35.5 * angle.cos() - GRID[1] as f32 * 0.5) * scale + viewport[1] as f32 * 0.5,
    ];
    door.cursor(pixel, viewport);
}

fn measure(field: &[[f32; 4]]) -> Result<[f64; 4], String> {
    let mut sums = [0.0_f64; 4];
    for (index, &[before, after, density, speed]) in field.iter().enumerate() {
        if ![before, after, density, speed]
            .iter()
            .all(|v| v.is_finite())
        {
            return Err(format!("Non-finite smoke field at cell {index}"));
        }
        if !(0.0..=2.001).contains(&density) || !(0.0..=8.0).contains(&speed) {
            return Err(format!(
                "Out-of-range smoke field at cell {index}: {density}, {speed}"
            ));
        }
        sums[0] += f64::from(before).powi(2);
        sums[1] += f64::from(after).powi(2);
        let x = index as u32 % GRID[0];
        // Exclude the hinge and the cell directly beside the leaf.
        if x > 132 {
            sums[2] += f64::from(density);
        }
        sums[3] = sums[3].max(f64::from(speed));
    }
    for value in &mut sums[..2] {
        *value = (*value / field.len() as f64).sqrt();
    }
    Ok(sums)
}

fn capture(
    room: &mut SmokeRoom,
    renderer: &mut Renderer,
    door: &SmokeDoor,
    out: Option<&Path>,
    name: &str,
) -> Result<(), String> {
    if let Some(out) = out {
        room.capture(renderer, door, &out.join(name))?;
    }
    Ok(())
}

fn opening(
    room: &mut SmokeRoom,
    renderer: &mut Renderer,
    viewport: [u32; 2],
    ramp: u32,
    output: Option<&Path>,
) -> Result<(SmokeDoor, Vec<[f32; 4]>), String> {
    room.reset(renderer);
    let mut door = SmokeDoor::default();
    for _ in 0..48 {
        room.step(renderer, &mut door);
    }
    cursor_on_arc(&mut door, viewport, 0.0);
    door.press();
    if !door.dragging() {
        return Err("The closed handle is outside the pointer hit area".into());
    }
    for tick in 0..216 {
        if tick < ramp {
            cursor_on_arc(&mut door, viewport, 1.48 * (tick + 1) as f32 / ramp as f32);
        } else if tick == ramp {
            door.release();
        }
        room.step(renderer, &mut door);
        if tick == 89 {
            capture(room, renderer, &door, output, "smoke-door-opening.png")?;
        }
    }
    if (door.angle() - 1.48).abs() > 0.01 {
        return Err(format!(
            "Door failed to track the open target: {}",
            door.angle()
        ));
    }
    Ok((door, room.diagnostics(renderer)?))
}

pub fn run(viewport: [u32; 2], output: Option<&Path>) -> Result<(), String> {
    if let Some(out) = output {
        std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    }
    let instance = native::instance();
    let mut renderer = pollster::block_on(SmokeRoom::renderer(
        &instance,
        None,
        viewport[0],
        viewport[1],
    ))?;
    println!(
        "Adapter: {} ({:?})",
        renderer.adapter_name, renderer.adapter_backend
    );
    let mut room = SmokeRoom::new(&renderer);
    let start = Instant::now();
    let mut door = SmokeDoor::default();
    room.reset(&renderer);
    for _ in 0..90 {
        room.step(&renderer, &mut door);
    }
    let closed = measure(&room.diagnostics(&renderer)?)?;
    capture(
        &mut room,
        &mut renderer,
        &door,
        output,
        "smoke-door-closed.png",
    )?;
    let (_, slow_field) = opening(&mut room, &mut renderer, viewport, 105, None)?;
    let slow = measure(&slow_field)?;
    let (mut door, fast_field) = opening(&mut room, &mut renderer, viewport, 18, output)?;
    let fast = measure(&fast_field)?;
    capture(
        &mut room,
        &mut renderer,
        &door,
        output,
        "smoke-door-open.png",
    )?;
    let path_difference: f64 = slow_field
        .iter()
        .zip(&fast_field)
        .enumerate()
        .filter(|(index, _)| *index as u32 % GRID[0] > 132)
        .map(|(_, (a, b))| f64::from((a[2] - b[2]).abs()))
        .sum();

    cursor_on_arc(&mut door, viewport, door_angle_for_pick());
    door.press();
    if !door.dragging() {
        return Err("The open handle could not be picked again".into());
    }
    cursor_on_arc(&mut door, viewport, 0.0);
    door.release();
    for _ in 0..42 {
        room.step(&renderer, &mut door);
    }
    let reclosed = measure(&room.diagnostics(&renderer)?)?;
    let elapsed = start.elapsed();
    println!(
        "Density in clear room: closed {:.4}, slow {:.3}, fast {:.3}, reclosed {:.3}",
        closed[2], slow[2], fast[2], reclosed[2]
    );
    println!(
        "Divergence RMS: closed {:.6} -> {:.6}; fast {:.6} -> {:.6}",
        closed[0], closed[1], fast[0], fast[1]
    );
    println!("Fast/slow density field L1 difference: {path_difference:.3}");
    println!(
        "Peak component speed: closed {:.3}, slow {:.3}, fast {:.3}",
        closed[3], slow[3], fast[3]
    );
    println!(
        "All 660 ticks and diagnostic readbacks: {:.2} s",
        elapsed.as_secs_f64()
    );
    if closed[2] > 0.001
        || fast[2] < 10.0
        || slow[2] < 10.0
        || path_difference < 5.0
        || closed[1] >= closed[0] * 0.9
        || fast[1] >= fast[0] * 0.9
        || door.angle() > 0.01
        || reclosed[2] < 5.0
    {
        return Err("Smoke GPU verification failed".into());
    }
    println!("Smoke GPU verification passed.");
    Ok(())
}

fn door_angle_for_pick() -> f32 {
    1.48
}
