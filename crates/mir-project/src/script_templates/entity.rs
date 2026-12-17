use mir_script::prelude::*;

/// Runs once per fixed simulation tick for this entity.
pub fn on_fixed_update(game: &mut Game) {
    // Uncomment to move horizontally with the player's input.
    // game.move_by(game.move_x() * 4.0 * game.dt(), 0.0, 0.0);
}
