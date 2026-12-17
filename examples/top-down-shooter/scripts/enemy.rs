use mir_script::prelude::*;

/// Ticks an enemy drifts before it leaves.
const LIFETIME: f64 = 300.0;
const SCORE: EntityId = EntityId(0x93630000_0000_4000_8000_000000000501);
const STARTS: EntityId = EntityId(0x93630000_0000_4000_8000_000000000502);
const STOPS: EntityId = EntityId(0x93630000_0000_4000_8000_000000000503);

// State slot 0 holds the tick the enemy entered the world and slot 1 its hit points.
// Field writes apply after the script stage, so the hit points count down in a state slot:
// two hits in one tick both count, and only the last one scores.

/// Each enemy drifts left at its own speed. The random stream is seeded from the entity ID,
/// so a replay gives every enemy the same drift.
pub fn on_start(game: &mut Game) {
    game.set_state(0, game.tick() as f64);
    let me = game.entity();
    let hp = game.field_number(me, "Enemy", "hp").unwrap_or(1.0);
    game.set_state(1, hp);
    game.add_variable(STARTS, 1.0);
    let vx = -(game.random_range(10, 21) as f32) / 10.0;
    let vy = game.random_range(-2, 3) as f32 / 10.0;
    game.set_velocity(vx, vy);
}

pub fn on_fixed_update(game: &mut Game) {
    if game.tick() as f64 - game.state(0) >= LIFETIME {
        let me = game.entity();
        let _ = game.despawn_spawned(me);
    }
}

/// A bullet's `Hit` takes one hit point; the last one scores and removes the enemy.
pub fn on_event(game: &mut Game, event: Event) {
    if !event.user("Hit") {
        return;
    }
    let hp = game.state(1);
    if hp <= 0.0 {
        return;
    }
    let hp = hp - 1.0;
    game.set_state(1, hp);
    let me = game.entity();
    game.set_field_number(me, "Enemy", "hp", hp);
    if hp <= 0.0 && game.despawn_spawned(me) {
        game.add_variable(SCORE, 1.0);
    }
}

pub fn on_stop(game: &mut Game) {
    game.add_variable(STOPS, 1.0);
}
