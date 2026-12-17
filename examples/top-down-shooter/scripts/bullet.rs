use mir_script::prelude::*;

/// Ticks a bullet lives before it removes itself.
const LIFETIME: f64 = 45.0;
/// Largest distance on each axis at which a bullet hits an enemy.
const HIT_DISTANCE: f32 = 0.5;
/// Game variables that count started and stopped spawned scripts.
const STARTS: EntityId = EntityId(0x93630000_0000_4000_8000_000000000502);
const STOPS: EntityId = EntityId(0x93630000_0000_4000_8000_000000000503);

// State slot 0 holds the tick the bullet entered the world. A reused bullet starts with
// fresh slots, so nothing carries over from an earlier bullet.

pub fn on_start(game: &mut Game) {
    game.set_state(0, game.tick() as f64);
    game.add_variable(STARTS, 1.0);
}

pub fn on_fixed_update(game: &mut Game) {
    let me = game.entity();
    if game.tick() as f64 - game.state(0) >= LIFETIME {
        let _ = game.despawn_spawned(me);
        return;
    }
    let Some([x, y, _]) = game.position_of(me) else {
        return;
    };
    let enemies = game.query("Enemy");
    for index in 0..enemies.len() {
        let Some(enemy) = enemies.get(index) else {
            break;
        };
        let Some([ex, ey, _]) = game.position_of(enemy) else {
            continue;
        };
        if (ex - x).abs() < HIT_DISTANCE && (ey - y).abs() < HIT_DISTANCE {
            let _ = game.emit_to("Hit", enemy).send();
            let _ = game.despawn_spawned(me);
            return;
        }
    }
}

/// A bullet that starts or ends a contact with any body (a rock, an enemy) is gone.
pub fn on_collision(game: &mut Game, _event: Event) {
    let me = game.entity();
    let _ = game.despawn_spawned(me);
}

pub fn on_stop(game: &mut Game) {
    game.add_variable(STOPS, 1.0);
}
