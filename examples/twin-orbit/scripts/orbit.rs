use mir_script::prelude::*;

// UUID suffixes match the names in main.mirscene and mir.project.toml.
const BASE: u128 = 0xa4740000_0000_4000_8000_000000000000;
const STATUS: EntityId = EntityId(BASE + 0x50);
const LEAKS: EntityId = EntityId(BASE + 0x503);
const RESULT: EntityId = EntityId(BASE + 0x504);
const IDLE: [f32; 4] = [0.06, 0.13, 0.19, 1.0];
const PINK: [f32; 4] = [1.0, 0.06, 0.19, 1.0];
const PILOTS: [[f32; 4]; 2] = [[0.03, 0.82, 1.0, 1.0], [1.0, 0.55, 0.07, 1.0]];
const GATES: [[f32; 2]; 4] = [[-5.7, 3.8], [0.0, 4.2], [-6.4, 0.0], [-5.7, -3.8]];
const WAVES: [&str; 4] = [
    "01   /   INTERCEPT THE PINK SHARDS",
    "02   /   POLAR CROSSING",
    "03   /   EQUATOR",
    "04   /   FINAL APPROACH",
];

// The arena runs in a single callback. A pulse from either pilot can finish
// the same shard, but only the pilot delivering the last hit gets that pip.
const ROUND: usize = 0; // 0 ready, 1..4 playing, 5 finished
const AGE: usize = 1; // negative ticks between waves
const MISSED: usize = 2;
const DUO: usize = 3;
const HP: usize = 4; // two shards
const COOLDOWN: usize = 6; // two pilots
const AIM: usize = 8; // two XY pairs

fn id(offset: usize) -> EntityId {
    EntityId(BASE + offset as u128)
}

fn length_squared([x, y]: [f32; 2]) -> f32 {
    x * x + y * y
}

// no_std on wasm32. Only nonzero vectors reach this function.
fn unit([x, y]: [f32; 2]) -> [f32; 2] {
    let square = x * x + y * y;
    // Start near the square root by halving the exponent.
    let mut length = f32::from_bits((square.to_bits() >> 1) + 0x1fc00000);
    for _ in 0..4 {
        length = 0.5 * (length + square / length);
    }
    [x / length, y / length]
}

// The host normalizes the half-angle quaternion. Use the better conditioned
// component on each side of the circle, including a shot directly to the left.
fn facing([x, y]: [f32; 2]) -> [f32; 4] {
    if x < 0.0 {
        [0.0, 0.0, 1.0 - x, y]
    } else {
        [0.0, 0.0, y, 1.0 + x]
    }
}

fn bind_crew(game: &mut Game) {
    let connected = game.pad_connected(1);
    let crew = if connected { 1.0 } else { 0.0 };
    if game.state(DUO) == crew {
        return;
    }
    game.set_state(DUO, crew);
    let _ = game.set_ui_text(id(0x51), if connected { "DUO" } else { "SOLO" });
    // Hide every part, not just the parent sprite. Rejoining resumes in place.
    for part in [0x11, 0x31, 0x70, 0x71, 0x72, 0x73] {
        game.set_visible(id(part), connected);
    }
}

pub fn on_start(game: &mut Game) {
    game.set_state(DUO, -1.0);
    bind_crew(game);
    for pilot in 0..2 {
        game.set_visible(id(0x20 + pilot), false);
    }
}

fn reset(game: &mut Game) {
    game.set_state(ROUND, 1.0);
    game.set_state(AGE, 0.0);
    game.set_state(MISSED, 0.0);
    for slot in 0x501..=0x506 {
        game.set_variable(id(slot), 0.0);
    }
    for pip in 0x100..0x108 {
        game.set_tint(id(pip), IDLE);
    }
    for pilot in 0..2 {
        game.set_state(COOLDOWN + pilot, 0.0);
        game.set_state(AIM + pilot * 2, if pilot == 0 { -1.0 } else { 1.0 });
        game.set_state(AIM + pilot * 2 + 1, 0.0);
    }
}

fn pad_fire(game: &Game, slot: usize) -> bool {
    game.pad_button(slot, 0) || game.pad_button(slot, 7)
}

fn launch(game: &Game) -> bool {
    game.pressed("fire")
        || game.mouse_pressed(0)
        || game.pressed("jump")
        || game.pad_pressed(0, 0)
        || game.pad_pressed(0, 7)
        || game.pad_pressed(1, 0)
        || game.pad_pressed(1, 7)
}

fn steer(game: &mut Game, slot: usize, restart: bool) -> ([f32; 2], [f32; 2]) {
    let ship = id(0x10 + slot);
    let [x, y, _] = if restart {
        [if slot == 0 { -2.0 } else { 2.0 }, 0.0, 0.0]
    } else {
        game.position_of(ship).unwrap_or([0.0; 3])
    };
    let mut travel = [game.pad_axis(slot, 0), game.pad_axis(slot, 1)];
    if length_squared(travel) < 0.04 {
        travel = if slot == 0 {
            [game.move_x(), game.move_y()]
        } else {
            [0.0; 2]
        };
    }
    if length_squared(travel) > 1.0 {
        travel = unit(travel);
    }
    let step = 5.0 * game.dt();
    let x = (x + step * travel[0]).clamp(-6.25, 6.25);
    let y = (y + step * travel[1]).clamp(-3.9, 3.9);
    game.set_position(ship, [x, y, 0.55]);

    let first = AIM + slot * 2;
    let stick = [game.pad_axis(slot, 2), game.pad_axis(slot, 3)];
    let mut aim = [game.state(first) as f32, game.state(first + 1) as f32];
    // A parked desktop cursor must never override the right stick.
    if length_squared(stick) >= 0.0625 {
        aim = unit(stick);
    } else if slot == 0
        && !pad_fire(game, slot)
        && let Some([px, py]) = game.pointer_world()
    {
        let to_pointer = [px - x, py - y];
        if length_squared(to_pointer) > 0.0001 {
            aim = unit(to_pointer);
        }
    }
    game.set_state(first, aim[0] as f64);
    game.set_state(first + 1, aim[1] as f64);
    game.set_rotation_quat(ship, facing(aim));
    ([x, y], aim)
}

fn pulse(
    game: &mut Game,
    pilot: usize,
    wave: usize,
    targets: [[f32; 2]; 2],
    at: [f32; 2],
    aim: [f32; 2],
) {
    let [x, y] = at;
    let [dx, dy] = aim;
    let mut range = 18.0;
    let mut hit = None;
    for (side, [tx, ty]) in targets.into_iter().enumerate() {
        if game.state(HP + side) < 1.0 {
            continue;
        }
        let along = (tx - x) * dx + (ty - y) * dy;
        let across = (tx - x) * dy - (ty - y) * dx;
        if along >= 0.0 && along < range && across.abs() <= 0.41 {
            range = along;
            hit = Some(side);
        }
    }
    if let Some(side) = hit {
        let hp = game.state(HP + side) - 1.0;
        game.set_state(HP + side, hp);
        if hp == 0.0 {
            game.add_variable(id(0x501 + pilot), 1.0);
            game.set_tint(id(0x100 + wave * 2 + side), PILOTS[pilot]);
        }
    }
    game.add_variable(id(0x505 + pilot), 1.0);
    game.set_state(COOLDOWN + pilot, 10.0);
    // Stop the flash at the perimeter of the playfield or the first hit.
    for (p, d, edge) in [(x, dx, 6.9), (y, dy, 4.5)] {
        if d.abs() > 0.0001 {
            let end = if d < 0.0 { -edge } else { edge };
            range = range.min((end - p) / d);
        }
    }
    let beam = id(0x20 + pilot);
    game.set_position(beam, [x + dx * range * 0.5, y + dy * range * 0.5, 0.18]);
    game.set_scale(beam, [range.max(0.01), 1.0, 1.0]);
    game.set_rotation_quat(beam, facing(aim));
    game.set_visible(beam, true);
}

pub fn on_fixed_update(game: &mut Game) {
    bind_crew(game);
    let mut round = game.state(ROUND) as usize;
    let restart = round == 0 || round == 5;
    if restart {
        if !launch(game) {
            return;
        }
        reset(game);
        round = 1;
    }

    let wave = round - 1;
    let age = game.state(AGE) as i32;
    let limit = 150 - wave as i32 * 18;
    if age == 0 {
        let _ = game.set_ui_text(STATUS, WAVES[wave]);
        game.set_state(HP, 3.0);
        game.set_state(HP + 1, 3.0);
    }
    let [gx, gy] = GATES[wave];
    let phase = 1.0 - 0.9 * age as f32 / limit as f32;
    let targets = [[gx * phase, gy * phase], [-gx * phase, -gy * phase]];
    for pilot in 0..2 {
        let (at, aim) = steer(game, pilot, restart);
        let cooldown = (game.state(COOLDOWN + pilot) - 1.0).max(0.0);
        game.set_state(COOLDOWN + pilot, cooldown);
        let firing = pad_fire(game, pilot)
            || (pilot == 0 && (game.action("fire") || game.mouse_button(0) || game.jump()));
        if age >= 0 && cooldown == 0.0 && firing {
            pulse(game, pilot, wave, targets, at, aim);
        } else if cooldown <= 7.0 || (pilot == 1 && !game.pad_connected(pilot)) {
            game.set_visible(id(0x20 + pilot), false);
        }
    }
    game.set_state(AGE, (age + 1) as f64);
    if age < 0 {
        return;
    }

    let mut missed = game.state(MISSED) as usize;
    let mut cleared = true;
    for (side, [x, y]) in targets.into_iter().enumerate() {
        let shard = id(0x40 + side);
        let hp = game.state(HP + side);
        if hp == 0.0 || age + 1 == limit {
            if hp > 0.0 {
                missed += 1;
                game.set_tint(id(0x100 + wave * 2 + side), PINK);
            }
            // Retire the whole hierarchy, including the rotating inner facets.
            game.set_position(shard, [0.0, -15.0, 0.25]);
        } else {
            cleared = false;
            let s = 0.70 + 0.10 * hp as f32;
            game.set_position(shard, [x, y, 0.25]);
            game.set_scale(shard, [s, s, 1.0]);
            game.set_rotation(shard, 0.7853982 + age as f32 * 0.03);
        }
    }
    if !cleared {
        return;
    }
    game.set_state(MISSED, missed as f64);
    game.set_variable(LEAKS, missed as f64);
    if missed >= 3 || round == GATES.len() {
        let win = missed < 3;
        game.set_variable(RESULT, if win { 1.0 } else { -1.0 });
        let message = if win {
            "ORBIT SECURE    /    FIRE TO REPLAY"
        } else {
            "CORE LOST    /    FIRE TO RETRY"
        };
        let _ = game.set_ui_text(STATUS, message);
        for pilot in 0..2 {
            game.set_visible(id(0x20 + pilot), false);
        }
        game.set_state(ROUND, 5.0);
    } else {
        game.set_state(ROUND, (round + 1) as f64);
        game.set_state(AGE, -30.0);
    }
}
