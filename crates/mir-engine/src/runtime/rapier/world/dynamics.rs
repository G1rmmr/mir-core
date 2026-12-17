//! Per-body mass, surface material and one-step external loads for physics v2.
use super::*;
use crate::{Body, CombineRule};

#[cfg(test)]
mod tests;

fn rule(value: CombineRule) -> CoefficientCombineRule {
    match value {
        CombineRule::Average => CoefficientCombineRule::Average,
        CombineRule::Min => CoefficientCombineRule::Min,
        CombineRule::Multiply => CoefficientCombineRule::Multiply,
        CombineRule::Max => CoefficientCombineRule::Max,
    }
}

pub(super) fn material(
    builder: ColliderBuilder,
    body: &Body,
    collider: Option<&Collider2D>,
) -> ColliderBuilder {
    builder
        .restitution(
            collider
                .and_then(|c| c.restitution)
                .unwrap_or(body.restitution),
        )
        .friction(collider.and_then(|c| c.friction).unwrap_or(body.friction))
        .restitution_combine_rule(rule(body.restitution_combine))
        .friction_combine_rule(rule(body.friction_combine))
}

/// A specified mass replaces density for the *whole* body. Keeping one density
/// across its parts preserves their area-weighted centre and rotational inertia.
pub(super) fn density_for_mass(pieces: &[Piece], mass: f32) -> f32 {
    let area: f32 = pieces
        .iter()
        .map(|part| part.builder.shape.mass_properties(1.).mass())
        .sum();
    mass / area
}

#[derive(Clone, Copy, Default)]
struct Load {
    force: glam::DVec2,
    impulse: glam::DVec2,
    queued: bool,
}

fn bounded(value: glam::DVec2) -> Vector {
    let max = f64::from(crate::runtime::MAX_LOAD);
    Vector::from_array(
        value
            .to_array()
            .map(|component| component.clamp(-max, max) as f32),
    )
}

/// Scripts can issue several commands to one body before the physics system
/// runs. A slot enters the work list at most once, including across a pause or
/// a despawn/respawn in the same tick. No scan is needed in an idle world.
pub(super) struct Loads {
    by_row: Vec<Load>,
    queued: Vec<usize>,
}

impl Loads {
    pub(super) fn new(rows: &[Row]) -> Self {
        let dynamic = rows
            .iter()
            .filter(|r| matches!(r.kind, Kind::Dynamic(_)))
            .count();
        Self {
            by_row: vec![Load::default(); rows.len()],
            queued: Vec::with_capacity(dynamic),
        }
    }

    fn add(&mut self, row: usize, value: [f32; 2], impulse: bool) -> bool {
        if !crate::runtime::valid_force(value) {
            return false;
        }
        let load = self.entry(row);
        let dest = if impulse {
            &mut load.impulse
        } else {
            &mut load.force
        };
        // Clamp only at consumption. Opposing inputs from separate callbacks
        // must still cancel, even after several paused ticks.
        *dest += glam::DVec2::from_array(value.map(f64::from));
        true
    }

    fn entry(&mut self, row: usize) -> &mut Load {
        let load = &mut self.by_row[row];
        if !load.queued {
            load.queued = true;
            self.queued.push(row);
        }
        load
    }

    pub(super) fn cancel(&mut self, row: usize) {
        let load = &mut self.by_row[row];
        load.force = glam::DVec2::ZERO;
        load.impulse = glam::DVec2::ZERO;
    }

    /// Run after velocity synchronisation and character pushing. An impulse
    /// submitted by a script must not be overwritten by this tick's initial pose.
    pub(super) fn apply(&self, rows: &[Row], world: &mut PhysicsWorld) {
        for &index in &self.queued {
            let row = &rows[index];
            let (true, Kind::Dynamic(handle)) = (row.active, row.kind) else {
                continue;
            };
            let load = &self.by_row[index];
            let body = &mut world.bodies[handle];
            if load.impulse != glam::DVec2::ZERO {
                // A newly activated spawn can still have zero inverse mass and
                // DisabledByParent colliders until Rapier's modified-body pass.
                // These dynamic rows allow both translations. Use their actual
                // shape masses for the identical centre-of-mass velocity change.
                let impulse = bounded(load.impulse);
                if body.mass() == 0. {
                    let mass: f32 = body.colliders().iter()
                        .map(|&handle| world.colliders[handle].mass())
                        .sum();
                    if mass > 0. {
                        body.set_linvel(body.linvel() + impulse / mass, true);
                    }
                } else {
                    body.apply_impulse(impulse, true);
                }
            }
            if load.force != glam::DVec2::ZERO {
                body.add_force(bounded(load.force), true);
            }
        }
    }

    pub(super) fn finish(&mut self, rows: &[Row], world: &mut PhysicsWorld) {
        // Rapier user forces persist. MIR applies each submission for one step.
        for &index in &self.queued {
            if self.by_row[index].force != glam::DVec2::ZERO
                && let Kind::Dynamic(handle) = rows[index].kind
            {
                world.bodies[handle].reset_forces(false);
            }
        }
        self.clear();
    }

    pub(super) fn clear(&mut self) {
        for index in self.queued.drain(..) {
            self.by_row[index] = Load::default();
        }
    }

    pub(super) fn hash_state(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        // Iterate in row order so interleaving commands to different bodies
        // cannot change a replay hash. Empty queues write no legacy bytes.
        if !self.queued.is_empty() {
            for (index, load) in self.by_row.iter().enumerate() {
                if load.force != glam::DVec2::ZERO || load.impulse != glam::DVec2::ZERO {
                    out.write_all(b"load")?;
                    out.write_all(&(index as u32).to_le_bytes())?;
                    for v in [load.force.x, load.force.y, load.impulse.x, load.impulse.y] {
                        out.write_all(&v.to_bits().to_le_bytes())?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl PhysicsV2 {
    // A scene link can fire after the logic graph but before its load reaches
    // the next physics step. The carry record is keyed by persistent UUID.
    pub(in crate::runtime) fn pending_load(&self, slot: usize) -> Option<([f64; 2], [f64; 2])> {
        let index = *self.by_slot.get(slot)? as usize;
        let load = self.loads.by_row.get(index)?;
        (load.force != glam::DVec2::ZERO || load.impulse != glam::DVec2::ZERO)
            .then_some((load.force.to_array(), load.impulse.to_array()))
    }

    pub(in crate::runtime) fn set_pending_load(
        &mut self,
        slot: usize,
        (force, impulse): ([f64; 2], [f64; 2]),
    ) {
        let Some(&index) = self.by_slot.get(slot) else { return };
        let row = index as usize;
        if self.rows.get(row).is_some_and(|r| matches!(r.kind, Kind::Dynamic(_))) {
            let load = self.loads.entry(row);
            load.force = glam::DVec2::from_array(force);
            load.impulse = glam::DVec2::from_array(impulse);
        }
    }

    fn dynamic_row(&self, entity: EntityId) -> Option<usize> {
        let index = *self.by_slot.get(entity.slot())? as usize;
        let row = self.rows.get(index)?;
        (row.active && row.entity == entity && matches!(row.kind, Kind::Dynamic(_)))
            .then_some(index)
    }

    pub(in crate::runtime) fn accepts_force(&self, entity: EntityId) -> bool {
        self.dynamic_row(entity).is_some()
    }

    pub(in crate::runtime) fn apply_force(&mut self, entity: EntityId, force: [f32; 2]) -> bool {
        self.dynamic_row(entity)
            .is_some_and(|index| self.loads.add(index, force, false))
    }

    pub(in crate::runtime) fn apply_impulse(
        &mut self,
        entity: EntityId,
        impulse: [f32; 2],
    ) -> bool {
        self.dynamic_row(entity)
            .is_some_and(|index| self.loads.add(index, impulse, true))
    }
}
