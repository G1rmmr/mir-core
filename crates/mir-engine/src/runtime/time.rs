//! World time state: the time scale, the game and real clocks, running timers and tweens.
//!
//! Clocks count thousandths of a tick in integers. Each tick the real clock gains 1000 and
//! the game clock gains the time scale (0 to 4000). Timers and tweens compute from these
//! integers, so they never drift. A scale change waits in `pending` and applies at the next
//! tick's `clock` system, so every system of a tick sees the same game time.
use super::{Diagnostic, Runtime, events};
use crate::storage::EntityId;
use crate::time::{
    Clock, DEFAULT_TIME_SCALE_MILLI, Ident, TweenSpec, TweenTarget, atan2, quantize_time_scale,
    sin_cos,
};
use serde::Serialize;
use uuid::Uuid;

/// Most times one timer may fire in a tick: the scale cap of 4 crossing a 1-tick period.
pub(super) const MAX_CROSSINGS: u32 = 4;

/// Ordered script requests between tween steps, independent of the active tween limit.
const MAX_TWEEN_REQUESTS: usize = 1024;

/// A project timer resolved for the runtime.
#[derive(Clone, Copy)]
pub(crate) struct TimerDef {
    pub name: Ident,
    pub ticks: u32,
    pub repeat: bool,
    pub clock: Clock,
    /// Index of the expiry event in the project's user events.
    pub event: u16,
}

#[derive(Clone, Copy, Serialize)]
struct Timer {
    def: u16,
    target: Uuid,
    /// Clock value, in thousandths of a tick, at which the timer fires next.
    due: u64,
    /// Thousandths between repeats; 0 for a one-shot timer.
    period: u64,
    #[serde(skip)]
    clock: Clock,
    /// Started before this tick's clock advance (by a spawn boundary callback): `due` holds
    /// only the length until `advance` adds the clock, so the timer counts from the same
    /// tick as one started later in the tick.
    #[serde(skip)]
    unbased: bool,
}

#[derive(Clone, Copy)]
struct Tween {
    spec: TweenSpec,
    handle: Option<EntityId>,
    from: [f32; 4],
    /// Values the target uses.
    count: u8,
    /// Clock value when the tween started.
    start: u64,
}

#[derive(Clone, Copy)]
struct TweenRequest {
    spec: TweenSpec,
    stop: bool,
    /// Change to the number of active targets when this request is applied.
    delta: i8,
}

/// Time state of one scene world.
pub(crate) struct Time {
    scale_milli: u16,
    pending: Option<u16>,
    game_milli: u64,
    real_milli: u64,
    /// Whole game ticks the current tick crossed (0 to 4).
    game_ticks: u32,
    /// The world set the scale or started a timer or tween; its state is hashed from then.
    touched: bool,
    /// The project declares timers, so time state is always hashed.
    declared: bool,
    defs: Vec<TimerDef>,
    /// Timer definition IDs, sorted, with their index in `defs`.
    by_id: Vec<(Uuid, u16)>,
    timers: Vec<Timer>,
    timer_capacity: usize,
    tweens: Vec<Tween>,
    tween_capacity: usize,
    /// Tween starts (`false`) and stops (`true`) scripts requested this tick, applied by the
    /// `tweens` system.
    requests: Vec<TweenRequest>,
    rejected: bool,
    reported: bool,
    two_dimensional: bool,
    /// The tick's clock has not advanced yet (set around the spawn boundary).
    early: bool,
}

impl Default for Time {
    fn default() -> Self {
        Self {
            scale_milli: DEFAULT_TIME_SCALE_MILLI,
            pending: None,
            game_milli: 0,
            real_milli: 0,
            game_ticks: 0,
            touched: false,
            declared: false,
            defs: Vec::new(),
            by_id: Vec::new(),
            timers: Vec::new(),
            timer_capacity: 0,
            tweens: Vec::new(),
            tween_capacity: 0,
            requests: Vec::new(),
            rejected: false,
            reported: false,
            two_dimensional: false,
            early: false,
        }
    }
}

/// Whether anything in the project can start a tween: a tween cue or graph node, or a
/// script (scripts decide at run time).
pub(super) fn may_tween(project: &crate::Project) -> bool {
    !project.scripts.is_empty()
        || !project.rust_modules.is_empty()
        || project.scenes().any(|scene| {
            scene
                .sequences
                .iter()
                .flat_map(|sequence| &sequence.cues)
                .any(|cue| matches!(cue.action, crate::direction::Action::Tween { .. }))
                || scene
                    .logic_graphs
                    .iter()
                    .flat_map(|graph| &graph.nodes)
                    .any(|node| {
                        matches!(node.operation, crate::logic_graph::Operation::Tween { .. })
                    })
        })
}

impl Time {
    pub(super) fn new(project: &crate::Project) -> Self {
        let defs: Vec<TimerDef> = project
            .timers
            .iter()
            .filter_map(|timer| {
                Some(TimerDef {
                    name: Ident::new(&timer.name).ok()?,
                    ticks: timer.ticks,
                    repeat: timer.repeat,
                    clock: timer.clock,
                    event: project.event_index(&timer.event)?,
                })
            })
            .collect();
        let mut by_id: Vec<(Uuid, u16)> = project
            .timers
            .iter()
            .enumerate()
            .map(|(index, timer)| (timer.id, index as u16))
            .collect();
        by_id.sort_unstable();
        let timer_capacity = if defs.is_empty() {
            0
        } else {
            usize::from(project.settings.time.timers)
        };
        let tween_capacity = if may_tween(project) {
            usize::from(project.settings.time.tweens)
        } else {
            0
        };
        Self {
            declared: !defs.is_empty(),
            defs,
            by_id,
            timers: Vec::with_capacity(timer_capacity),
            timer_capacity,
            tweens: Vec::with_capacity(tween_capacity),
            tween_capacity,
            two_dimensional: project.settings.two_dimensional,
            ..Self::default()
        }
    }

    /// An empty time state that holds what [`Time::carry_into`] moves out of this world
    /// while the world itself is rewound. Its timers are swapped in, and it has room for
    /// every tween that can survive a scene change.
    pub(super) fn scratch(&self) -> Self {
        Self {
            tweens: Vec::with_capacity(self.tween_capacity),
            ..Self::default()
        }
    }

    /// Back to the state of a freshly loaded world.
    pub(super) fn reset(&mut self) {
        self.scale_milli = DEFAULT_TIME_SCALE_MILLI;
        self.pending = None;
        self.game_milli = 0;
        self.real_milli = 0;
        self.game_ticks = 0;
        self.touched = false;
        self.timers.clear();
        self.tweens.clear();
        self.requests.clear();
        self.rejected = false;
        self.reported = false;
        self.early = false;
    }

    /// Moves the state the session owns into `next`, the world entered by a replacing
    /// scene change: the scale and a pending one, both clocks, the timers without a target
    /// or addressed to a persistent entity, plus time scale and persistent-field tweens.
    /// Entity handles are rebound after the entities enter the destination world.
    pub(super) fn carry_into(&mut self, next: &mut Time, persistent: impl Fn(Uuid) -> bool) {
        next.scale_milli = self.scale_milli;
        next.pending = self.pending;
        next.game_milli = self.game_milli;
        next.real_milli = self.real_milli;
        next.touched = self.touched;
        self.timers.retain(|timer| timer.target.is_nil() || persistent(timer.target));
        next.timers.clear();
        std::mem::swap(&mut self.timers, &mut next.timers);
        next.tweens.clear();
        next.tweens.extend(self.tweens.iter().copied().filter(|tween| match tween.spec.target {
            TweenTarget::TimeScale => true,
            TweenTarget::Field { entity, .. } => persistent(entity),
            _ => false,
        }));
    }

    /// Applies a pending scale and advances both clocks by one tick. While the game is
    /// `paused` by a command, game time stands still as at scale 0 and the scale is kept.
    pub(super) fn advance(&mut self, paused: bool) {
        if let Some(scale) = self.pending.take() {
            self.scale_milli = scale;
        }
        let before = self.game_milli / 1000;
        self.game_milli += if paused {
            0
        } else {
            u64::from(self.scale_milli)
        };
        self.real_milli += 1000;
        self.game_ticks = (self.game_milli / 1000 - before) as u32;
        if std::mem::take(&mut self.early) {
            for index in 0..self.timers.len() {
                let timer = self.timers[index];
                if timer.unbased {
                    self.timers[index].due = timer.due + self.now(timer.clock);
                    self.timers[index].unbased = false;
                }
            }
        }
    }

    /// Marks the part of the tick before the clock advances, where spawn boundary callbacks
    /// may start timers; [`Time::advance`] ends it.
    pub(super) fn begin_early(&mut self) {
        self.early = true;
    }

    /// The tick's game-time interval for the real interval `dt`. At the default scale this
    /// is `dt` itself, bit for bit.
    pub(super) fn game_dt(&self, dt: f32, paused: bool) -> f32 {
        if paused {
            0.
        } else if self.scale_milli == DEFAULT_TIME_SCALE_MILLI {
            dt
        } else {
            dt * (f32::from(self.scale_milli) / 1000.)
        }
    }

    /// Whether this world reserved room for tweens.
    pub(super) fn may_tween(&self) -> bool {
        self.tween_capacity > 0
    }

    pub(super) fn game_ticks(&self) -> u32 {
        self.game_ticks
    }

    pub(crate) fn scale_milli(&self) -> u16 {
        self.scale_milli
    }

    pub(super) fn paused(&self) -> bool {
        self.scale_milli == 0
    }

    fn now(&self, clock: Clock) -> u64 {
        match clock {
            Clock::Game => self.game_milli,
            Clock::Real => self.real_milli,
        }
    }

    /// Whether the state hash covers time state.
    pub(super) fn active(&self) -> bool {
        self.declared || self.touched
    }

    /// Requests a scale (in thousandths) for the next tick.
    pub(crate) fn set_scale(&mut self, milli: u16) {
        self.pending = Some(milli.min(crate::time::MAX_TIME_SCALE_MILLI));
        self.touched = true;
    }

    /// A `set_time_scale` command: requests `milli` and stops a running time scale tween,
    /// which would otherwise overwrite the request in the same tick's tween step.
    pub(crate) fn command_scale(&mut self, milli: u16) {
        if let Some(at) = self
            .tweens
            .iter()
            .position(|tween| tween.spec.target == TweenTarget::TimeScale)
        {
            self.tweens.remove(at);
            // The first pending scale command will now act on an empty slot.
            if let Some(first) = self.requests.iter_mut()
                .find(|request| request.spec.target == TweenTarget::TimeScale)
            {
                first.delta += 1;
            }
        }
        self.set_scale(milli);
    }

    pub(crate) fn def_by_id(&self, id: Uuid) -> Option<u16> {
        self.by_id
            .binary_search_by_key(&id, |&(id, _)| id)
            .ok()
            .map(|at| self.by_id[at].1)
    }

    pub(crate) fn def_by_name(&self, name: &str) -> Option<u16> {
        self.defs
            .iter()
            .position(|def| def.name.as_str() == name)
            .map(|index| index as u16)
    }

    fn timer_index(&self, def: u16, target: Uuid) -> Option<usize> {
        self.timers
            .iter()
            .position(|timer| timer.def == def && timer.target == target)
    }

    /// Whether a start of `def` for `target` would find room, given the starts `staged` by
    /// the call but not applied yet. A restart of a running or already staged timer always
    /// fits; other staged starts take a slot each, counted once per timer and target.
    pub(crate) fn timer_fits<I>(&self, def: u16, target: Uuid, staged: I) -> bool
    where
        I: Iterator<Item = (u16, Uuid)> + Clone,
    {
        if self.timer_index(def, target).is_some() || staged.clone().any(|k| k == (def, target)) {
            return true;
        }
        let new = staged
            .clone()
            .enumerate()
            .filter(|&(at, (d, t))| {
                self.timer_index(d, t).is_none() && !staged.clone().take(at).any(|k| k == (d, t))
            })
            .count();
        self.timers.len() + new < self.timer_capacity
    }

    /// Records a start refused for lack of room, for the scene's one capacity diagnostic.
    pub(crate) fn refuse(&mut self) {
        self.rejected = true;
    }

    /// Starts or restarts timer `def` for `target` (nil for none). `ticks` 0 uses the
    /// definition's length. Returns `false` when the world's timers are full.
    pub(crate) fn start_timer(&mut self, def: u16, target: Uuid, ticks: u32) -> bool {
        let Some(definition) = self.defs.get(usize::from(def)).copied() else {
            return false;
        };
        self.touched = true;
        let ticks = if ticks == 0 { definition.ticks } else { ticks };
        let length = u64::from(ticks) * 1000;
        let timer = Timer {
            def,
            target,
            due: if self.early {
                length
            } else {
                self.now(definition.clock) + length
            },
            period: if definition.repeat { length } else { 0 },
            clock: definition.clock,
            unbased: self.early,
        };
        if let Some(index) = self.timer_index(def, target) {
            self.timers[index] = timer;
        } else if self.timers.len() < self.timer_capacity {
            self.timers.push(timer);
        } else {
            self.rejected = true;
            return false;
        }
        true
    }

    /// Cancels timer `def` for `target`; returns whether it was running.
    pub(crate) fn cancel_timer(&mut self, def: u16, target: Uuid) -> bool {
        let Some(index) = self.timer_index(def, target) else {
            return false;
        };
        self.touched = true;
        self.timers.remove(index);
        true
    }

    /// Whole ticks (rounded up) until timer `def` for `target` fires, if it is running.
    pub(crate) fn remaining(&self, def: u16, target: Uuid) -> Option<u64> {
        let timer = self.timers[self.timer_index(def, target)?];
        let now = if timer.unbased {
            0
        } else {
            self.now(timer.clock)
        };
        Some(timer.due.saturating_sub(now).div_ceil(1000))
    }

    pub(super) fn reserve_tween_requests(&mut self) {
        self.requests.reserve_exact(MAX_TWEEN_REQUESTS);
    }

    pub(super) fn request_mark(&self) -> (usize, bool) {
        (self.requests.len(), self.rejected)
    }

    pub(super) fn rollback_requests(&mut self, (len, rejected): (usize, bool)) {
        self.requests.truncate(len);
        self.rejected = rejected;
    }

    /// Predict membership only. Keep the commands in order so omitted start
    /// values are still read after rules and graphs in the tween step.
    pub(crate) fn request(&mut self, spec: TweenSpec, stop: bool) -> Result<bool, &'static str> {
        let present = self.requests.iter().rev()
            .find(|queued| queued.spec.target == spec.target)
            .map_or_else(|| self.tween_running(&spec.target), |queued| !queued.stop);
        if !stop && !present {
            let change = self.requests.iter().map(|r| isize::from(r.delta)).sum();
            if self.tweens.len().saturating_add_signed(change) >= self.tween_capacity {
                self.refuse();
                return Ok(false);
            }
        }
        if self.requests.len() >= MAX_TWEEN_REQUESTS {
            return Err("Script tween request capacity exceeded for this tick.");
        }
        let delta = i8::from(!stop) - i8::from(present);
        self.requests.push(TweenRequest { spec, stop, delta });
        Ok(true)
    }

    /// Whether a tween runs on `target`.
    pub(crate) fn tween_running(&self, target: &TweenTarget) -> bool {
        self.tweens.iter().any(|tween| tween.spec.target == *target)
    }

    /// Drops the timers addressed to entity `id` and the tweens on storage row `handle`.
    pub(super) fn forget(&mut self, id: Uuid, handle: EntityId) {
        if !id.is_nil() {
            self.timers.retain(|timer| timer.target != id);
            // An on_stop callback may have queued a tween on the leaving entity.
            self.requests.retain(|request| request.spec.target.entity() != Some(id));
        }
        self.tweens.retain(|tween| tween.handle != Some(handle));
    }

    /// Hashes the scale, both clocks and every running timer and tween.
    pub(super) fn hash(&self, writer: &mut impl std::io::Write) -> Result<(), serde_json::Error> {
        serde_json::to_writer(
            &mut *writer,
            &(
                self.scale_milli,
                self.pending,
                self.game_milli,
                self.real_milli,
            ),
        )?;
        for timer in &self.timers {
            serde_json::to_writer(&mut *writer, timer)?;
        }
        for tween in &self.tweens {
            serde_json::to_writer(&mut *writer, &(&tween.spec, tween.from, tween.start))?;
        }
        Ok(())
    }

    /// Fires the timers that are due in the order they were first started (a restart keeps
    /// its place): each crossing stages the definition's user event from the nil sender, and
    /// a timer's crossings in one tick go out together before the next timer's. One-shot
    /// timers end; repeating ones move their due time by whole periods.
    fn expire(&mut self, events: &mut events::TickEvents) {
        // The write cursor never overtakes the reader. Keep firing in start order,
        // moving each survivor at most once, even if every other timer expires.
        let mut kept = 0;
        for index in 0..self.timers.len() {
            let mut timer = self.timers[index];
            let now = self.now(timer.clock);
            let definition = self.defs[usize::from(timer.def)];
            let mut due = timer.due;
            let mut crossings = 0;
            let mut ended = false;
            while due <= now && crossings < MAX_CROSSINGS {
                crossings += 1;
                let target = Some(timer.target).filter(|id| !id.is_nil());
                events.user.mark();
                if events
                    .user
                    .begin(&events.user_schema, definition.event, target)
                    .is_ok()
                {
                    let _ = events.user.send(Uuid::nil());
                }
                if timer.period == 0 {
                    ended = true;
                    break;
                }
                due += timer.period;
            }
            if !ended {
                if kept != index || timer.due != due {
                    timer.due = due;
                    self.timers[kept] = timer;
                }
                kept += 1;
            }
        }
        self.timers.truncate(kept);
    }
}

impl Runtime {
    pub(super) fn rebind_carried_tweens(&mut self) {
        let mut tweens = std::mem::take(&mut self.time.tweens);
        tweens.retain_mut(|tween| {
            let TweenTarget::Field { entity, component, .. } = tween.spec.target else {
                return true;
            };
            tween.handle = self.resolve(entity).filter(|&handle| self.components.has(handle, component.as_str()));
            tween.handle.is_some()
        });
        self.time.tweens = tweens;
    }

    /// The time scale this tick runs at: 0 while game time is paused, 1 at normal speed.
    pub fn time_scale(&self) -> f32 {
        f32::from(self.time.scale_milli) / 1000.
    }

    /// The `timers` system: sends the user events of the timers due this tick. They are
    /// published with the tick's script emits and delivered the next tick.
    pub(super) fn expire_timers(&mut self) {
        if !self.time.timers.is_empty() {
            self.time.expire(&mut self.events);
        }
        self.report_time_overflow();
    }

    fn report_time_overflow(&mut self) {
        if self.time.rejected && !self.time.reported {
            self.time.reported = true;
            self.diagnostics.push(Diagnostic {
                severity: crate::runtime::DiagnosticSeverity::Notice,
                entity: None,
                file: "time".into(),
                message: format!(
                    "Timer or tween capacity full ({} timers, {} tweens): further starts are refused in this scene.",
                    self.time.timer_capacity, self.time.tween_capacity
                ),
            });
        }
    }

    /// Starts `spec`, replacing a tween already on the same target. Returns `false` when
    /// the target is missing or the world's tweens are full.
    pub(crate) fn start_tween(&mut self, spec: TweenSpec) -> bool {
        self.time.touched = true;
        let handle = match spec.target.entity() {
            Some(id) => match self.resolve(id) {
                Some(handle) => Some(handle),
                None => return false,
            },
            None => None,
        };
        let Some(count) = self.tween_count(&spec.target) else {
            return false;
        };
        let from = match spec.from {
            Some(from) => from,
            None => match self.tween_value(&spec.target, handle) {
                Some(value) => value,
                None => return false,
            },
        };
        let tween = Tween {
            spec,
            handle,
            from,
            count,
            start: self.time.now(spec.effective_clock()),
        };
        let time = &mut self.time;
        if let Some(existing) = time
            .tweens
            .iter_mut()
            .find(|t| t.spec.target == spec.target)
        {
            *existing = tween;
        } else if time.tweens.len() < time.tween_capacity {
            time.tweens.push(tween);
        } else {
            time.rejected = true;
            return false;
        }
        true
    }

    /// Stops the tween on `target`, leaving the property at its current value.
    pub(crate) fn stop_tween(&mut self, target: &TweenTarget) -> bool {
        let Some(index) = self
            .time
            .tweens
            .iter()
            .position(|t| t.spec.target == *target)
        else {
            return false;
        };
        self.time.tweens.remove(index);
        true
    }

    fn tween_count(&self, target: &TweenTarget) -> Option<u8> {
        let field = match target {
            TweenTarget::Field {
                component, field, ..
            } => Some(
                &self
                    .component_definitions
                    .get(component.as_str())?
                    .fields
                    .get(field.as_str())?
                    .kind,
            ),
            _ => None,
        };
        crate::time::arity(target, self.time.two_dimensional, field).map(|arity| arity.count as u8)
    }

    /// The property's current value.
    fn tween_value(&self, target: &TweenTarget, handle: Option<EntityId>) -> Option<[f32; 4]> {
        let two_dimensional = self.time.two_dimensional;
        let mut out = [0.; 4];
        match (target, handle) {
            (TweenTarget::TimeScale, _) => {
                out[0] = f32::from(self.time.pending.unwrap_or(self.time.scale_milli)) / 1000.;
            }
            (TweenTarget::Position { .. }, Some(h)) => {
                out[..3].copy_from_slice(&self.transforms.get(h)?.position);
            }
            (TweenTarget::Scale { .. }, Some(h)) => {
                out[..3].copy_from_slice(&self.transforms.get(h)?.scale);
            }
            (TweenTarget::Rotation { .. }, Some(h)) => {
                let rotation = self.transforms.get(h)?.rotation;
                if two_dimensional {
                    out[0] = (2. * atan2(f64::from(rotation[2]), f64::from(rotation[3]))) as f32;
                } else {
                    out = rotation;
                }
            }
            (TweenTarget::Color { .. }, Some(h)) => {
                out = match self.overrides.tint.get(h) {
                    Some(tint) => *tint,
                    None => self.authored.entities[h.slot()].visual.as_ref()?.color,
                };
            }
            (TweenTarget::LightOpacity { .. }, Some(h)) => {
                out[0] = match self.direction.light_opacity(h.slot()) {
                    Some(opacity) => opacity,
                    None => self.authored.entities[h.slot()].light.as_ref()?.color[3],
                };
            }
            (
                TweenTarget::Field {
                    component, field, ..
                },
                Some(h),
            ) => {
                if let Some(number) = self
                    .components
                    .number(h, component.as_str(), field.as_str())
                {
                    out[0] = number as f32;
                } else {
                    let items = self
                        .components
                        .json(h, component.as_str(), field.as_str())?
                        .as_array()?;
                    for (slot, item) in out.iter_mut().zip(items) {
                        *slot = item.as_f64()? as f32;
                    }
                }
            }
            _ => return None,
        }
        Some(out)
    }

    /// Writes a tween value; returns `false` when the target is gone.
    fn write_tween(&mut self, tween: &Tween, value: [f64; 4]) -> bool {
        let count = usize::from(tween.count);
        let target = tween.spec.target;
        if let Some(id) = target.entity()
            && self.resolve(id) != tween.handle
        {
            return false;
        }
        let clamp = |v: f64, min: f64, max: f64| v.clamp(min, max) as f32;
        match (target, tween.handle) {
            (TweenTarget::TimeScale, _) => {
                if let Some(milli) = quantize_time_scale(clamp(value[0], 0., 4.)) {
                    self.time.set_scale(milli);
                }
            }
            (TweenTarget::Position { .. }, Some(h)) => {
                let Some(transform) = self.transforms.get_mut(h) else {
                    return false;
                };
                for (axis, v) in transform.position.iter_mut().zip(value).take(count) {
                    *axis = clamp(v, -1_000_000., 1_000_000.);
                }
            }
            (TweenTarget::Scale { .. }, Some(h)) => {
                let Some(transform) = self.transforms.get_mut(h) else {
                    return false;
                };
                for (axis, v) in transform.scale.iter_mut().zip(value).take(count) {
                    *axis = clamp(v, 0.0001, 10_000.);
                }
            }
            (TweenTarget::Rotation { .. }, Some(h)) => {
                let two_dimensional = count == 1;
                let Some(transform) = self.transforms.get_mut(h) else {
                    return false;
                };
                if two_dimensional {
                    let (sin, cos) = sin_cos(value[0] * 0.5);
                    transform.rotation = [0., 0., sin as f32, cos as f32];
                } else {
                    let length = value.iter().map(|v| v * v).sum::<f64>().sqrt();
                    if length > 1e-9 {
                        transform.rotation = value.map(|v| (v / length) as f32);
                    }
                }
            }
            (TweenTarget::Color { .. }, Some(h)) => {
                let _ = self
                    .overrides
                    .tint
                    .insert(h, value.map(|v| clamp(v, 0., 1.)));
            }
            (TweenTarget::LightOpacity { .. }, Some(h)) => {
                self.direction
                    .set_light_opacity(h.slot(), clamp(value[0], 0., 1.));
            }
            (
                TweenTarget::Field {
                    component, field, ..
                },
                Some(h),
            ) => {
                use crate::script_vm::FieldValue;
                let value = match count {
                    1 => FieldValue::Number(value[0].clamp(-1e9, 1e9)),
                    2 => FieldValue::Vec2([value[0].clamp(-1e9, 1e9), value[1].clamp(-1e9, 1e9)]),
                    _ => FieldValue::Color(value.map(|v| v.clamp(0., 1.))),
                };
                return self
                    .components
                    .set_field(h, component.as_str(), field.as_str(), value);
            }
            _ => return false,
        }
        true
    }

    /// The `tweens` system: applies the tween requests scripts made this tick, then writes
    /// every running tween's value for this tick and ends those that reached their length.
    pub(super) fn step_tweens(&mut self) {
        for index in 0..self.time.requests.len() {
            let TweenRequest { spec, stop, .. } = self.time.requests[index];
            if stop {
                self.stop_tween(&spec.target);
            } else {
                self.start_tween(spec);
            }
        }
        self.time.requests.clear();
        // Apply all property writes in their original order, including the final
        // value of a completed tween, before discarding the unused tail.
        let mut kept = 0;
        for index in 0..self.time.tweens.len() {
            let tween = self.time.tweens[index];
            let spec = tween.spec;
            let span = u64::from(spec.ticks) * 1000;
            let elapsed = self
                .time
                .now(spec.effective_clock())
                .saturating_sub(tween.start);
            let done = elapsed >= span;
            let mut value = spec.to.map(f64::from);
            if !done {
                let eased = spec.easing.apply(elapsed as f64 / span as f64);
                let mut to = value;
                // Blend quaternions along the shorter arc.
                if tween.count == 4
                    && matches!(spec.target, TweenTarget::Rotation { .. })
                    && (0..4)
                        .map(|i| f64::from(tween.from[i]) * to[i])
                        .sum::<f64>()
                        < 0.
                {
                    to = to.map(|v| -v);
                }
                for (i, slot) in value.iter_mut().enumerate() {
                    let from = f64::from(tween.from[i]);
                    *slot = from + (to[i] - from) * eased;
                }
            }
            let alive = self.write_tween(&tween, value);
            if alive && !done {
                if kept != index {
                    self.time.tweens[kept] = tween;
                }
                kept += 1;
            }
        }
        self.time.tweens.truncate(kept);
        self.report_time_overflow();
    }
}

#[cfg(test)]
mod tests {
    mod expiry;
    use super::*;
    use crate::{
        Entity, Project, UiKind,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::Command,
        logic_graph::{Graph, Node, Operation},
        runtime::{Input, checkpoint::state_hash, events::Event},
        time::{Easing, TimerDefinition},
    };

    const TICK: f32 = 1. / 60.;

    fn timer(name: &str, ticks: u32, repeat: bool, clock: Clock, event: &str) -> TimerDefinition {
        TimerDefinition {
            id: Uuid::new_v4(),
            name: name.into(),
            ticks,
            repeat,
            clock,
            event: event.into(),
        }
    }

    fn rule(trigger: Trigger, clock: Clock, cues: Vec<(u32, Action)>) -> Sequence {
        Sequence {
            id: Uuid::new_v4(),
            name: "Rule".into(),
            trigger,
            repeat: false,
            condition: None,
            cues: cues
                .into_iter()
                .map(|(tick, action)| Cue {
                    id: Uuid::new_v4(),
                    tick,
                    action,
                })
                .collect(),
            timing_constraints: Vec::new(),
            clock,
        }
    }

    fn command(command: Command) -> Action {
        Action::Gameplay { command }
    }

    fn tween(target: TweenTarget, to: [f32; 4], ticks: u32, clock: Clock) -> Action {
        Action::Tween {
            tween: TweenSpec {
                target,
                from: Some([0.; 4]),
                to,
                ticks,
                easing: Easing::Linear,
                clock,
            },
        }
    }

    fn project() -> Project {
        let mut project = Project::new("Time".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.events.insert("done".into(), Default::default());
        project
            .events
            .insert("real_done".into(), Default::default());
        project
    }

    fn sprite(project: &mut Project, name: &str) -> Uuid {
        let entity = Entity::sprite(name, [0.; 3], [1.; 3], [1.; 4]);
        let id = entity.id;
        project.scene.entities.push(entity);
        id
    }

    fn x(world: &Runtime, id: Uuid) -> f32 {
        world
            .transforms
            .get(world.entity_handle(id).unwrap())
            .unwrap()
            .position[0]
    }

    /// Names of the user events and signal channels in the tick's events.
    fn fired(world: &Runtime) -> (Vec<u16>, Vec<u16>) {
        let mut users = Vec::new();
        let mut signals = Vec::new();
        for event in world.events.current() {
            match event {
                Event::User { event, .. } => users.push(*event),
                Event::Signal { channel } => signals.push(*channel),
                _ => {}
            }
        }
        (users, signals)
    }

    #[test]
    fn pause_freezes_game_time_while_real_clocks_scripts_and_rules_run() {
        let mut project = project();
        let game = timer("game", 3, false, Clock::Game, "done");
        let real = timer("real", 3, false, Clock::Real, "real_done");
        let (game_id, real_id) = (game.id, real.id);
        project.timers = vec![game, real];
        let a = sprite(&mut project, "A");
        let b = sprite(&mut project, "B");
        let button = Entity::ui_control(UiKind::Button, [0.; 3]);
        let button_id = button.id;
        project.scene.entities.push(button);
        // A v1 script that moves by 60·dt each tick: it keeps running while paused, with dt 0.
        let mut walker = Entity::sprite("Walker", [0.; 3], [1.; 3], [1.; 4]);
        walker.script = Some("scripts/walker.rs".into());
        let walker_id = walker.id;
        project.scene.entities.push(walker);
        super::super::tests::install_callback(
            &mut project,
            "scripts/walker.rs",
            "mir_fixed_update",
            "",
            "(call $move (f32.mul (local.get $dt) (f32.const 60)) (f32.const 0) (f32.const 0))",
        );
        project.scene.sequences = vec![
            rule(
                Trigger::SceneStarted,
                Clock::Game,
                vec![
                    (0, command(Command::SetTimeScale { scale: 0. })),
                    (
                        0,
                        command(Command::StartTimer {
                            timer: game_id,
                            target: None,
                        }),
                    ),
                    (
                        0,
                        command(Command::StartTimer {
                            timer: real_id,
                            target: None,
                        }),
                    ),
                    (
                        0,
                        tween(
                            TweenTarget::Position { entity: a },
                            [10., 0., 0., 0.],
                            10,
                            Clock::Game,
                        ),
                    ),
                    (
                        0,
                        tween(
                            TweenTarget::Position { entity: b },
                            [10., 0., 0., 0.],
                            10,
                            Clock::Real,
                        ),
                    ),
                    (2, command(Command::EmitSignal { channel: 5 })),
                ],
            ),
            rule(
                Trigger::SceneStarted,
                Clock::Real,
                vec![(2, command(Command::EmitSignal { channel: 6 }))],
            ),
            rule(
                Trigger::ButtonPressed { entity: button_id },
                Clock::Game,
                vec![(0, command(Command::SetTimeScale { scale: 1. }))],
            ),
            rule(
                Trigger::UserEvent {
                    event: "real_done".into(),
                    entity: None,
                },
                Clock::Game,
                vec![(0, command(Command::EmitSignal { channel: 8 }))],
            ),
        ];
        let wait = Uuid::new_v4();
        let signal = Uuid::new_v4();
        project.scene.logic_graphs.push(Graph {
            id: Uuid::new_v4(),
            name: "Wait".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            entry: wait,
            locals: [crate::game_state::Value::Number(0.); crate::logic_graph::LOCALS],
            nodes: vec![
                Node {
                    id: wait,
                    position: [0; 2],
                    operation: Operation::Wait { ticks: 2 },
                    next: Some(signal),
                    otherwise: None,
                },
                Node {
                    id: signal,
                    position: [0; 2],
                    operation: Operation::Command {
                        command: Command::EmitSignal { channel: 7 },
                    },
                    next: None,
                    otherwise: None,
                },
            ],
            clock: Clock::Game,
        });
        let mut world = Runtime::new(&project).unwrap();
        let mut log = Vec::new();
        for tick in 0..12 {
            let input = if tick == 6 {
                Input {
                    clicked_button: Some(button_id),
                    ..Default::default()
                }
            } else {
                Input::default()
            };
            world.step(TICK, input);
            log.push(fired(&world));
            if (1..=6).contains(&tick) {
                assert_eq!(world.time_scale(), 0., "tick {tick}");
                assert_eq!(x(&world, a), 0., "tick {tick}");
            }
        }
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        let done = project.event_index("done").unwrap();
        let real_done = project.event_index("real_done").unwrap();
        let ticks_with = |pick: &dyn Fn(&(Vec<u16>, Vec<u16>)) -> bool| -> Vec<usize> {
            log.iter()
                .enumerate()
                .filter(|(_, f)| pick(f))
                .map(|(t, _)| t)
                .collect()
        };
        // The real timer fires on real tick 3; the rule hears it the next tick.
        assert_eq!(ticks_with(&|f| f.0.contains(&real_done)), [3]);
        assert_eq!(ticks_with(&|f| f.1.contains(&8)), [4]);
        // The real-clock cue at tick 2 runs on time; game-clock waits and cues stay frozen
        // until the button resumes game time at tick 7.
        assert_eq!(ticks_with(&|f| f.1.contains(&6)), [2]);
        // Game time: tick 0 at scale 1, paused for ticks 1..=6, scale 1 again from tick 7.
        // The game clock reads 1000 after tick 0 and 1000·(t - 5) after tick t ≥ 7.
        assert_eq!(ticks_with(&|f| f.1.contains(&5)), [8]);
        assert_eq!(ticks_with(&|f| f.1.contains(&7)), [8]);
        assert_eq!(ticks_with(&|f| f.0.contains(&done)), [9]);
        // A started at game time 1000; after tick 11 the game clock reads 6000, so A ran 5
        // game ticks. B (real clock) finished its 10 ticks.
        assert_eq!(x(&world, a), 5.);
        assert_eq!(x(&world, b), 10.);
        // The script ran every tick but moved only on unpaused ticks.
        assert!(
            (x(&world, walker_id) - 6.).abs() < 1e-4,
            "{}",
            x(&world, walker_id)
        );
    }

    #[test]
    fn half_scale_fires_a_game_timer_on_tick_six_and_a_real_timer_on_tick_three() {
        let mut project = project();
        let game = timer("game", 3, false, Clock::Game, "done");
        let real = timer("real", 3, false, Clock::Real, "real_done");
        let (game_id, real_id) = (game.id, real.id);
        project.timers = vec![game, real];
        project.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![
                (0, command(Command::SetTimeScale { scale: 0.5 })),
                (
                    0,
                    command(Command::StartTimer {
                        timer: game_id,
                        target: None,
                    }),
                ),
                (
                    0,
                    command(Command::StartTimer {
                        timer: real_id,
                        target: None,
                    }),
                ),
            ],
        ));
        let mut world = Runtime::new(&project).unwrap();
        let mut fired_at = Vec::new();
        for tick in 0..10 {
            world.step(TICK, Input::default());
            for event in fired(&world).0 {
                fired_at.push((tick, event));
            }
        }
        let done = project.event_index("done").unwrap();
        let real_done = project.event_index("real_done").unwrap();
        assert_eq!(fired_at, [(3, real_done), (6, done)]);
        assert_eq!(world.time_scale(), 0.5);
    }

    #[test]
    fn quadruple_scale_skips_no_cue_and_a_one_tick_repeat_fires_four_times_a_tick() {
        let mut project = project();
        let repeat = timer("beat", 1, true, Clock::Game, "done");
        let repeat_id = repeat.id;
        project.timers = vec![repeat];
        let mut cues = vec![
            (0, command(Command::SetTimeScale { scale: 4. })),
            (
                0,
                command(Command::StartTimer {
                    timer: repeat_id,
                    target: None,
                }),
            ),
        ];
        cues.extend((1..=20).map(|tick| {
            (
                tick,
                command(Command::EmitSignal {
                    channel: tick as u16,
                }),
            )
        }));
        project
            .scene
            .sequences
            .push(rule(Trigger::SceneStarted, Clock::Game, cues));
        let mut world = Runtime::new(&project).unwrap();
        let mut signals = Vec::new();
        let mut users = Vec::new();
        for _ in 0..8 {
            world.step(TICK, Input::default());
            let (user, signal) = fired(&world);
            users.push(user.len());
            signals.extend(signal);
        }
        signals.sort_unstable();
        assert_eq!(signals, (1..=20).collect::<Vec<u16>>());
        // Tick 0 starts the timer at scale 1; from tick 1 each tick crosses four game ticks.
        assert_eq!(users[0], 0);
        assert!(users[1..].iter().all(|&n| n == 4), "{users:?}");
    }

    #[test]
    fn tweens_follow_the_closed_form_end_exactly_and_replay_identically() {
        let mut project = project();
        let mut light = Entity::sprite("Lamp", [0.; 3], [1.; 3], [1.; 4]);
        light.light = Some(Default::default());
        let lamp = light.id;
        project.scene.entities.push(light);
        let a = sprite(&mut project, "A");
        let spec = TweenSpec {
            target: TweenTarget::LightOpacity { entity: lamp },
            from: Some([0.2, 0., 0., 0.]),
            to: [0.9, 0., 0., 0.],
            ticks: 7,
            easing: Easing::QuadInOut,
            clock: Clock::Game,
        };
        project.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![
                (0, Action::Tween { tween: spec }),
                (
                    0,
                    tween(
                        TweenTarget::Position { entity: a },
                        [3., -2., 0., 0.],
                        4,
                        Clock::Game,
                    ),
                ),
                // A second tween on the same position replaces the first.
                (
                    1,
                    Action::Tween {
                        tween: TweenSpec {
                            from: None,
                            easing: Easing::BackOut,
                            ..match tween(
                                TweenTarget::Position { entity: a },
                                [5., 5., 0., 0.],
                                3,
                                Clock::Game,
                            ) {
                                Action::Tween { tween } => tween,
                                _ => unreachable!(),
                            }
                        },
                    },
                ),
            ],
        ));
        let run = |project: &Project| {
            let mut world = Runtime::new(project).unwrap();
            let slot = world.entity_handle(lamp).unwrap().slot();
            let mut values = Vec::new();
            for _ in 0..9 {
                world.step(TICK, Input::default());
                values.push(world.direction.light_opacity(slot).unwrap());
            }
            (world, values)
        };
        let (world, values) = run(&project);
        for (tick, value) in values.iter().enumerate() {
            let p = (tick as f64 / 7.).min(1.);
            let expected = if p >= 1. {
                0.9f32
            } else {
                (0.2f32 as f64 + (0.9f32 as f64 - 0.2f32 as f64) * Easing::QuadInOut.apply(p))
                    as f32
            };
            assert_eq!(value.to_bits(), expected.to_bits(), "tick {tick}");
        }
        assert_eq!(values[7], 0.9);
        // The replacing tween started at tick 1 from (0.75, -0.5) and ended at tick 4.
        let position = world
            .transforms
            .get(world.entity_handle(a).unwrap())
            .unwrap()
            .position;
        assert_eq!(position, [5., 5., 0.]);
        assert!(world.time.tweens.is_empty());
        let (other, _) = run(&project);
        assert_eq!(state_hash(&world).unwrap(), state_hash(&other).unwrap());
    }

    #[test]
    fn tween_request_budget_is_independent_of_live_slots_and_rolls_back() {
        let mut project = project();
        let a = sprite(&mut project, "A");
        let b = sprite(&mut project, "B");
        project.settings.time.tweens = 1;
        let action = tween(TweenTarget::Position { entity: a }, [3.; 4], 30, Clock::Game);
        let Action::Tween { tween: spec } = action else { unreachable!() };
        project.scene.sequences.push(rule(Trigger::SceneStarted, Clock::Game, vec![(0, action)]));
        let mut world = Runtime::new(&project).unwrap();
        world.time.reserve_tween_requests();
        let prior = world.time.request_mark();
        let b_spec = TweenSpec { target: TweenTarget::Position { entity: b }, ..spec };
        for _ in 0..MAX_TWEEN_REQUESTS {
            assert_eq!(world.time.request(spec, false), Ok(true));
        }
        assert!(world.time.request(spec, true).is_err());
        world.time.rollback_requests(prior);
        assert_eq!(world.time.request(b_spec, false), Ok(true));
        let accepted = world.time.request_mark();
        assert_eq!(world.time.request(spec, false), Ok(false));
        assert_eq!(world.time.request(b_spec, true), Ok(true));
        world.time.rollback_requests(accepted);
        assert!(!world.time.rejected);
        assert_eq!(world.time.request(spec, false), Ok(false));
        world.time.forget(b, world.entity_handle(b).unwrap());
        assert_eq!(world.time.request(spec, false), Ok(true));
    }

    #[test]
    fn full_capacity_refuses_with_one_diagnostic_and_missing_targets_are_dropped() {
        let mut project = project();
        project.settings.time.tweens = 1;
        let a = sprite(&mut project, "A");
        let b = sprite(&mut project, "B");
        project.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![
                (
                    0,
                    tween(
                        TweenTarget::Position { entity: a },
                        [1.; 4],
                        30,
                        Clock::Game,
                    ),
                ),
                (
                    0,
                    tween(
                        TweenTarget::Position { entity: b },
                        [1.; 4],
                        30,
                        Clock::Game,
                    ),
                ),
                (
                    1,
                    Action::Tween {
                        tween: TweenSpec {
                            target: TweenTarget::Scale { entity: b },
                            from: None,
                            to: [2.; 4],
                            ticks: 30,
                            easing: Easing::Linear,
                            clock: Clock::Game,
                        },
                    },
                ),
            ],
        ));
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(TICK, Input::default());
        }
        let time: Vec<_> = world
            .diagnostics
            .iter()
            .filter(|d| d.file == "time")
            .collect();
        assert_eq!(time.len(), 1, "{:?}", world.diagnostics);
        assert_eq!(world.time.tweens.len(), 1);
        // A start for an entity outside the world is refused; forgetting a row drops its tweens.
        assert!(!world.start_tween(TweenSpec {
            target: TweenTarget::Color {
                entity: Uuid::new_v4()
            },
            from: None,
            to: [1.; 4],
            ticks: 2,
            easing: Easing::Linear,
            clock: Clock::Game,
        }));
        let handle = world.entity_handle(a).unwrap();
        world.time.forget(a, handle);
        assert!(world.time.tweens.is_empty());
    }

    #[test]
    fn rewind_resets_time_and_only_touched_worlds_hash_time() {
        let mut project = project();
        let a = sprite(&mut project, "A");
        // A tween cue that never fires reserves room for tweens.
        project.scene.sequences.push(rule(
            Trigger::Signal { channel: 99 },
            Clock::Game,
            vec![(
                0,
                tween(TweenTarget::Position { entity: a }, [1.; 4], 5, Clock::Game),
            )],
        ));
        let untouched = Runtime::new(&project).unwrap();
        let baseline = state_hash(&untouched).unwrap();
        let mut world = Runtime::new(&project).unwrap();
        assert!(!world.time.active());
        assert_eq!(state_hash(&world).unwrap(), baseline);
        world.apply_gameplay_command(Command::SetTimeScale { scale: 1. });
        assert!(world.time.active());
        assert_ne!(state_hash(&world).unwrap(), baseline);
        world.apply_gameplay_command(Command::SetTimeScale { scale: 2. });
        world.step(TICK, Input::default());
        assert!(world.start_tween(TweenSpec {
            target: TweenTarget::Position { entity: a },
            from: None,
            to: [4.; 4],
            ticks: 10,
            easing: Easing::Linear,
            clock: Clock::Game,
        }));
        world.step(TICK, Input::default());
        assert_eq!(world.time_scale(), 2.);
        world.rewind_native();
        assert_eq!(world.time_scale(), 1.);
        assert!(!world.time.active() && world.time.tweens.is_empty());
        assert_eq!(world.time.game_milli, 0);
        assert_eq!(x(&world, a), 0.);
    }

    #[test]
    fn timers_reach_scripts_rules_and_graphs_the_tick_after_expiry() {
        let mut project = project();
        let ping = timer("ping", 2, false, Clock::Real, "done");
        let ping_id = ping.id;
        project.timers = vec![ping];
        let target = sprite(&mut project, "Target");
        let other = sprite(&mut project, "Other");
        project.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![(
                0,
                command(Command::StartTimer {
                    timer: ping_id,
                    target: Some(target),
                }),
            )],
        ));
        // Only rules listening on the target (or on everyone) hear a targeted expiry.
        for (entity, channel) in [(Some(target), 1), (Some(other), 2), (None, 3)] {
            project.scene.sequences.push(rule(
                Trigger::UserEvent {
                    event: "done".into(),
                    entity,
                },
                Clock::Game,
                vec![(0, command(Command::EmitSignal { channel }))],
            ));
        }
        let node = Uuid::new_v4();
        project.scene.logic_graphs.push(Graph {
            id: Uuid::new_v4(),
            name: "Listener".into(),
            trigger: Trigger::UserEvent {
                event: "done".into(),
                entity: Some(target),
            },
            repeat: false,
            entry: node,
            locals: [crate::game_state::Value::Number(0.); crate::logic_graph::LOCALS],
            nodes: vec![Node {
                id: node,
                position: [0; 2],
                operation: Operation::Command {
                    command: Command::EmitSignal { channel: 4 },
                },
                next: None,
                otherwise: None,
            }],
            clock: Clock::Game,
        });
        let mut world = Runtime::new(&project).unwrap();
        let mut log = Vec::new();
        for _ in 0..5 {
            world.step(TICK, Input::default());
            log.push(fired(&world));
        }
        let done = project.event_index("done").unwrap();
        assert_eq!(log[2].0, [done]);
        let mut heard = log[3].1.clone();
        heard.sort_unstable();
        assert_eq!(heard, [1, 3, 4]);
        assert!(
            log.iter()
                .enumerate()
                .all(|(t, f)| t == 2 || f.0.is_empty())
        );
        let expiry = world
            .events
            .dispatch
            .iter()
            .any(|e| matches!(e, Event::User { sender, .. } if sender.is_nil()));
        assert!(!expiry, "delivered only once");
    }

    #[test]
    fn validation_refuses_bad_tweens_timers_and_scales() {
        let mut project = project();
        let mut body = Entity::sprite("Crate", [0.; 3], [1.; 3], [1.; 4]);
        body.body = Some(Default::default());
        let crate_id = body.id;
        project.scene.entities.push(body);
        let a = sprite(&mut project, "A");
        project.components.insert(
            "Health".into(),
            serde_json::from_value(serde_json::json!({"fields": {
                "value": {"type": "number", "default": 1},
                "alive": {"type": "boolean", "default": true},
            }}))
            .unwrap(),
        );
        project
            .scene
            .entities
            .iter_mut()
            .find(|e| e.id == a)
            .unwrap()
            .components
            .insert(
                "Health".into(),
                serde_json::from_value(serde_json::json!({"value": 1, "alive": true})).unwrap(),
            );
        let check = |project: &Project, target: TweenTarget, to: [f32; 4]| {
            crate::time::validate_tween(
                project,
                &project.scene,
                &TweenSpec {
                    target,
                    from: None,
                    to,
                    ticks: 10,
                    easing: Easing::Linear,
                    clock: Clock::Game,
                },
            )
        };
        let field = |name: &str| TweenTarget::Field {
            entity: a,
            component: Ident::new("Health").unwrap(),
            field: Ident::new(name).unwrap(),
        };
        assert!(
            check(
                &project,
                TweenTarget::Position { entity: crate_id },
                [0.; 4]
            )
            .unwrap_err()
            .contains("body")
        );
        assert!(check(&project, field("value"), [5., 0., 0., 0.]).is_ok());
        assert!(
            check(&project, field("missing"), [5.; 4])
                .unwrap_err()
                .contains("unknown field")
        );
        assert!(check(&project, field("alive"), [1.; 4]).is_err());
        assert!(check(&project, TweenTarget::Color { entity: a }, [2., 0., 0., 1.]).is_err());
        assert!(
            check(&project, TweenTarget::LightOpacity { entity: a }, [0.5; 4])
                .unwrap_err()
                .contains("light")
        );
        assert!(check(&project, TweenTarget::TimeScale, [4.5, 0., 0., 0.]).is_err());
        assert!(check(&project, TweenTarget::Scale { entity: a }, [0., 1., 1., 0.]).is_err());
        assert!(
            check(
                &project,
                TweenTarget::Position {
                    entity: Uuid::new_v4()
                },
                [0.; 4]
            )
            .is_err()
        );
        let scene = project.scene.clone();
        let valid = |command| crate::gameplay::validate_command(command, &scene, &project);
        assert!(valid(Command::SetTimeScale { scale: 4. }));
        assert!(!valid(Command::SetTimeScale { scale: 4.5 }));
        assert!(!valid(Command::SetTimeScale { scale: f32::NAN }));
        assert!(!valid(Command::StartTimer {
            timer: Uuid::new_v4(),
            target: None
        }));
        let mut undeclared = project.clone();
        undeclared
            .timers
            .push(timer("t", 5, false, Clock::Game, "nope"));
        assert!(undeclared.validate().unwrap_err().contains("not declared"));
        let mut valid_project = project.clone();
        valid_project
            .timers
            .push(timer("t", 5, false, Clock::Game, "done"));
        valid_project.validate().unwrap();
        valid_project
            .timers
            .push(timer("t", 6, false, Clock::Game, "done"));
        assert!(valid_project.validate().is_err());
        let mut tween_cue = project.clone();
        tween_cue.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![(
                0,
                tween(
                    TweenTarget::Rotation { entity: crate_id },
                    [1.; 4],
                    5,
                    Clock::Game,
                ),
            )],
        ));
        assert!(
            tween_cue
                .validate()
                .unwrap_err()
                .contains("invalid tween cue")
        );
    }

    #[test]
    fn pause_freezes_a_running_dash_and_resume_completes_the_remaining_distance() {
        let mut project = Project::new("Dash".into(), "starter-2d").unwrap();
        project.settings.two_dimensional = true;
        let player = project
            .scene
            .entities
            .iter_mut()
            .find(|e| e.player_controller.is_some())
            .expect("the starter needs a playable character");
        let speed = 18.;
        player.dash = Some(crate::effects::Dash2D {
            speed,
            duration: TICK * 3.,
            ..Default::default()
        });
        let player_id = player.id;
        let mut world = Runtime::new(&project).unwrap();
        let dash = Input {
            dash: true,
            move_x: 1.,
            ..Default::default()
        };
        let handle = world.entity_handle(player_id).unwrap();
        let position = |w: &Runtime| w.transforms.get(handle).unwrap().position;
        let start = position(&world);
        world.step(TICK, dash);
        let frozen = position(&world);
        assert!((frozen[0] - start[0] - speed * TICK).abs() < 1e-5);
        world.apply_gameplay_command(Command::SetTimeScale { scale: 0. });
        for _ in 0..5 {
            world.step(TICK, Input::default());
            assert_eq!(position(&world), frozen);
        }
        world.apply_gameplay_command(Command::SetTimeScale { scale: 1. });
        // No directional input or new dash. The original burst must continue
        // for exactly two more ticks, then stay at its endpoint.
        for ticks in [2., 3., 3.] {
            world.step(TICK, Input::default());
            assert!((position(&world)[0] - start[0] - speed * TICK * ticks).abs() < 1e-5);
        }
        assert!(
            world.snapshot().entities.iter().all(|e| e
                .transform
                .position
                .iter()
                .all(|v| v.is_finite()))
        );
    }

    fn collisions(world: &Runtime) -> usize {
        world
            .events
            .current()
            .iter()
            .filter(|event| matches!(event, Event::Collision { .. }))
            .count()
    }

    #[test]
    fn pause_and_resume_keep_contacts_without_separation_or_reentry() {
        let mut project = project();
        let mut floor = Entity::sprite("Floor", [0., 0., 0.], [4., 0.2, 1.], [1.; 4]);
        floor.body = Some(crate::Body {
            kind: crate::BodyKind::Static,
            ..Default::default()
        });
        let mut crate_ = Entity::sprite("Crate", [0., 0.3, 0.], [0.2, 0.2, 1.], [1.; 4]);
        crate_.body = Some(Default::default());
        crate_.gameplay.report_contacts = true;
        let crate_id = crate_.id;
        project.scene.entities.extend([floor, crate_]);
        // A collision rule makes the world report contacts.
        let mut landed = rule(
            Trigger::Collision {
                entity: crate_id,
                entered: true,
            },
            Clock::Game,
            vec![(0, command(Command::EmitSignal { channel: 1 }))],
        );
        landed.repeat = true;
        project.scene.sequences.push(landed);
        let mut world = Runtime::new(&project).unwrap();
        let mut entered = None;
        for tick in 0..120 {
            world.step(TICK, Input::default());
            if collisions(&world) > 0 {
                entered = Some(tick);
                break;
            }
        }
        assert!(entered.is_some(), "the crate never landed");
        // Resting on the floor: no more contact events at normal speed, paused or resumed.
        for tick in 0..40 {
            match tick {
                10 => world.apply_gameplay_command(Command::SetTimeScale { scale: 0. }),
                20 => world.apply_gameplay_command(Command::SetTimeScale { scale: 1. }),
                _ => {}
            }
            world.step(TICK, Input::default());
            assert_eq!(collisions(&world), 0, "tick {tick}");
        }
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
    }

    fn graph(entry: Uuid, nodes: Vec<Node>) -> Graph {
        Graph {
            id: Uuid::new_v4(),
            name: "Graph".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            entry,
            locals: [crate::game_state::Value::Number(0.); crate::logic_graph::LOCALS],
            nodes,
            clock: Clock::Game,
        }
    }

    fn node(id: Uuid, operation: Operation, next: Option<Uuid>) -> Node {
        Node {
            id,
            position: [0; 2],
            operation,
            next,
            otherwise: None,
        }
    }

    fn signal(channel: u16) -> Operation {
        Operation::Command {
            command: Command::EmitSignal { channel },
        }
    }

    #[test]
    fn graph_waits_count_from_their_due_time_at_faster_scales() {
        let mut project = project();
        // wait 3 → signal 1 → wait 3 → signal 2, like rule cues at ticks 3 and 6.
        let ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        project.scene.logic_graphs.push(graph(
            ids[0],
            vec![
                node(ids[0], Operation::Wait { ticks: 3 }, Some(ids[1])),
                node(ids[1], signal(1), Some(ids[2])),
                node(ids[2], Operation::Wait { ticks: 3 }, Some(ids[3])),
                node(ids[3], signal(2), None),
            ],
        ));
        // A loop of wait 1 → signal 3 runs once per game tick, up to four times a tick.
        let (wait, emit) = (Uuid::new_v4(), Uuid::new_v4());
        project.scene.logic_graphs.push(graph(
            wait,
            vec![
                node(wait, Operation::Wait { ticks: 1 }, Some(emit)),
                node(emit, signal(3), Some(wait)),
            ],
        ));
        let run = |milli: f32, steps: usize| {
            let mut world = Runtime::new(&project).unwrap();
            world.apply_gameplay_command(Command::SetTimeScale { scale: milli });
            (0..steps)
                .map(|_| {
                    world.step(TICK, Input::default());
                    fired(&world).1
                })
                .collect::<Vec<_>>()
        };
        let on = |log: &[Vec<u16>], channel| -> Vec<usize> {
            log.iter()
                .enumerate()
                .filter(|(_, s)| s.contains(&channel))
                .map(|(t, _)| t)
                .collect()
        };
        let count = |signals: &Vec<u16>| signals.iter().filter(|&&c| c == 3).count();
        // Scale 2: game ticks 0, 2, 4, 6 → due 3 runs at 4, due 6 at 6.
        let doubled = run(2., 6);
        assert_eq!(on(&doubled, 1), [2]);
        assert_eq!(on(&doubled, 2), [3]);
        assert!(doubled[1..].iter().all(|s| count(s) == 2), "{doubled:?}");
        // Scale 4: the 1-tick loop runs four times a tick, as a 1-tick repeating timer fires.
        let quadrupled = run(4., 5);
        assert_eq!(on(&quadrupled, 1), [1]);
        assert_eq!(on(&quadrupled, 2), [2]);
        assert!(
            quadrupled[1..].iter().all(|s| count(s) == 4),
            "{quadrupled:?}"
        );
        // Scale 1 keeps the old one-wait-per-tick schedule.
        let normal = run(1., 8);
        assert_eq!(on(&normal, 1), [3]);
        assert_eq!(on(&normal, 2), [6]);
        assert!(normal[1..].iter().all(|s| count(s) == 1), "{normal:?}");
    }

    #[test]
    fn script_timer_room_counts_each_new_timer_once() {
        let mut project = project();
        project.settings.time.timers = 2;
        project.timers = vec![
            timer("a", 10, false, Clock::Game, "done"),
            timer("b", 10, false, Clock::Game, "done"),
            timer("c", 10, false, Clock::Game, "done"),
        ];
        let mut time = Time::new(&project);
        let nil = Uuid::nil();
        assert!(time.start_timer(0, nil, 0));
        let fits = |def, keys: &[u16]| time.timer_fits(def, nil, keys.iter().map(|&d| (d, nil)));
        // One slot left: a staged restart and the running timer take no extra room.
        assert!(fits(1, &[]));
        assert!(fits(1, &[1]));
        assert!(fits(2, &[0]));
        assert!(fits(0, &[1, 2]));
        // A staged new timer, counted once however often it was started, fills the slot.
        assert!(!fits(2, &[1, 1]));
    }

    #[test]
    fn set_time_scale_stops_a_running_time_scale_tween() {
        let mut project = project();
        // A 1 → 0.2 slow-motion tween over 10 ticks from the first tick.
        project.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![(
                0,
                tween(TweenTarget::TimeScale, [0.2, 0., 0., 0.], 10, Clock::Real),
            )],
        ));
        let mut world = Runtime::new(&project).unwrap();
        world.step(TICK, Input::default());
        assert!(world.time.tween_running(&TweenTarget::TimeScale));
        world.step(TICK, Input::default());
        world.apply_gameplay_command(Command::SetTimeScale { scale: 1. });
        assert!(!world.time.tween_running(&TweenTarget::TimeScale));
        for _ in 0..4 {
            world.step(TICK, Input::default());
            assert_eq!(world.time_scale(), 1.);
        }
    }

    #[test]
    fn timers_started_at_the_spawn_boundary_count_from_the_same_tick() {
        let mut project = project();
        let early = timer("early", 3, false, Clock::Game, "done");
        let late = timer("late", 3, false, Clock::Game, "real_done");
        let late_id = late.id;
        project.timers = vec![early, late];
        project.scene.sequences.push(rule(
            Trigger::SceneStarted,
            Clock::Game,
            vec![(
                0,
                command(Command::StartTimer {
                    timer: late_id,
                    target: None,
                }),
            )],
        ));
        let mut world = Runtime::new(&project).unwrap();
        // What the spawn boundary of tick 0 does for a callback that starts a timer.
        world.time.begin_early();
        assert!(world.time.start_timer(0, Uuid::nil(), 0));
        assert_eq!(world.time.remaining(0, Uuid::nil()), Some(3));
        let (done, real_done) = (
            project.event_index("done").unwrap(),
            project.event_index("real_done").unwrap(),
        );
        let mut log = Vec::new();
        for _ in 0..6 {
            world.step(TICK, Input::default());
            log.push(fired(&world).0);
        }
        let on = |event| log.iter().position(|users| users.contains(&event));
        assert_eq!(on(done), Some(3));
        assert_eq!(on(done), on(real_done));
    }
}
