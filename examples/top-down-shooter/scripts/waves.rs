use mir_script::prelude::*;

/// Ticks between enemies.
const INTERVAL: u64 = 30;

/// Sends an enemy from the right edge every half second, cycling through five lanes.
pub fn on_fixed_update(game: &mut Game) {
    let tick = game.tick();
    if tick % INTERVAL != INTERVAL / 2 {
        return;
    }
    let Some(enemy) = game.prefab("Enemy") else {
        return;
    };
    let lane = (tick / INTERVAL) % 5;
    let y = -3.0 + lane as f32 * 1.5;
    let _ = game.spawn_prefab(enemy).at(8.0, y).send();
}
