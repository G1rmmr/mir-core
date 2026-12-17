use mir_script::prelude::*;

/// Ticks between shots while jump is held.
const COOLDOWN: f64 = 8.0;

// State slot 31 holds the tick of the last shot. Each bullet removes itself
// (`scripts/bullet.rs`).

pub fn on_fixed_update(game: &mut Game) {
    let me = game.entity();
    let [x, y, z] = game.position_of(me).unwrap_or([0.0; 3]);
    let step = 6.0 * game.dt();
    let (dx, dy) = (game.move_x() * step, game.move_y() * step);
    game.set_position(me, [x + dx, y + dy, z]);
    let tick = game.tick() as f64;
    if !game.jump() || tick - game.state(31) < COOLDOWN {
        return;
    }
    let Some(bullet) = game.prefab("Bullet") else {
        return;
    };
    if game.spawn_prefab(bullet).at(x + 0.6, y).velocity(14.0, 0.0).send().is_some() {
        game.set_state(31, tick);
    }
}
