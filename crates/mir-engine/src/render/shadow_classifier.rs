//! Bounded, allocation-free selection of the direct shadow algorithm per light.
//!
//! Costs are deterministic work estimates, not calibrated device timings. The
//! field's fixed generation cost is charged once per view. A caller may only
//! advertise eligibility when its coverage and geometry checks are conservative.

use crate::effects::MAX_LIGHT_LIMIT;
use uuid::Uuid;

const ENTER_GAIN: f64 = 0.15;
const KEEP_GAIN: f64 = 0.05;
const ENTER_FRAMES: u8 = 3;

/// Numeric representation is shared with the light uniform shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ShadowPath {
    #[default]
    Polar = 0,
    DistanceField = 1,
    Refined = 2,
    Unshadowed = 3,
}

impl ShadowPath {
    fn uses_field(self) -> bool {
        matches!(self, Self::DistanceField | Self::Refined)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FrameInput {
    pub supported: bool,
    pub field_cached: bool,
    pub field_pixels: u32,
    /// Number of flood dispatches (including the unit correction).
    pub flood_dispatches: u8,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LightInput {
    pub id: Uuid,
    pub affected_pixels: u32,
    pub candidate_edges: u32,
    pub projected_radius: f32,
    pub important: bool,
    pub geometry_safe: bool,
    /// An eligible local projection exists, but a polar row must remain available.
    pub refined_safe: bool,
    pub polar_cached: bool,
    pub receiver_safe: bool,
    pub covered: bool,
    /// True only when the caller can reproduce the legacy no-blocker result.
    pub no_blockers: bool,
    /// Independent demand, for example CPU light transport / radiance inputs.
    pub needs_polar: bool,
    /// Ray exhaustion and any local query failure can be handled without a
    /// polar row. This is deliberately separate from static geometry checks.
    pub fallback_safe: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ShadowPlan {
    pub paths: [ShadowPath; MAX_LIGHT_LIMIT],
    pub needs_field: bool,
    polar: [bool; MAX_LIGHT_LIMIT],
    count: usize,
}

impl ShadowPlan {
    fn new(lights: &[LightInput], paths: [ShadowPath; MAX_LIGHT_LIMIT]) -> Self {
        let count = lights.len().min(MAX_LIGHT_LIMIT);
        let mut polar = [false; MAX_LIGHT_LIMIT];
        for (i, light) in lights[..count].iter().enumerate() {
            polar[i] =
                light.needs_polar || matches!(paths[i], ShadowPath::Polar | ShadowPath::Refined);
        }
        Self {
            needs_field: paths[..count].iter().any(|p| p.uses_field()),
            paths,
            polar,
            count,
        }
    }

    pub fn needs_polar(&self, row: usize) -> bool {
        self.polar.get(row).copied().unwrap_or(false)
    }

    /// A failed field generation invalidates all dependent direct paths.
    /// Call this before building rows or encoding any dependent draw.
    pub fn fallback_to_polar(&mut self) {
        for i in 0..self.count {
            if self.paths[i].uses_field() {
                self.paths[i] = ShadowPath::Polar;
                self.polar[i] = true;
            }
        }
        self.needs_field = false;
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Work {
    cpu: f64,
    gpu: f64,
}

impl Work {
    fn add(self, other: Self) -> Self {
        Self {
            cpu: self.cpu + other.cpu,
            gpu: self.gpu + other.gpu,
        }
    }
    fn replacing(self, old: Self, new: Self) -> Self {
        Self {
            cpu: self.cpu - old.cpu + new.cpu,
            gpu: self.gpu - old.gpu + new.gpu,
        }
    }
    fn bottleneck(self) -> f64 {
        self.cpu.max(self.gpu)
    }
}

/// Conservative work proxy. CPU intersections and GPU texture accesses are
/// measured in separate units and converted by an explicit heuristic factor.
/// No GPU timing or readback enters the simulation or replay state.
fn light_work(light: LightInput, path: ShadowPath) -> Work {
    let pixels = f64::from(light.affected_pixels);
    // Approximate one CPU segment intersection as several GPU sample units.
    let build = if light.polar_cached { 0.0 } else { f64::from(light.candidate_edges) * crate::effects::SHADOW_SAMPLES as f64 * 8.0 };
    let cpu = if light.needs_polar || matches!(path, ShadowPath::Polar | ShadowPath::Refined) {
        build
    } else {
        0.0
    };
    // The legacy PCSS-like radial filter reads at most 29 depth samples.
    // Ray march cost increases with the projected light radius and complexity.
    let radius = f64::from(light.projected_radius);
    let steps = (radius / 16.0 + 4.0 + f64::from(light.candidate_edges) / 16.0).clamp(4.0, 96.0);
    let samples = match path {
        ShadowPath::Polar => 29.0,
        ShadowPath::DistanceField => steps + 2.0,
        ShadowPath::Refined => {
            // Owner-sensitive recipients have to branch directly to polar.
            // For the remaining pixels allow for occasional local failures.
            let failure_fraction = if light.receiver_safe && light.covered { 0.25 } else { 0.65 };
            steps + 2.0 + 29.0 * failure_fraction
        }
        ShadowPath::Unshadowed => 0.0,
    };
    Work {
        cpu,
        gpu: pixels * samples,
    }
}

fn field_work(input: FrameInput) -> Work {
    if input.field_cached {
        return Work::default();
    }
    Work {
        cpu: 0.0,
        gpu: f64::from(input.field_pixels) * (5.0 + 10.0 * f64::from(input.flood_dispatches)),
    }
}

pub(super) fn candidate(input: FrameInput, light: LightInput) -> ShadowPath {
    if light.no_blockers {
        return ShadowPath::Unshadowed;
    }
    if !input.supported
        || input.field_pixels == 0
        || light.affected_pixels == 0
        || !light.projected_radius.is_finite()
        || light.projected_radius <= 0.0
    {
        return ShadowPath::Polar;
    }
    if !light.important && light.covered && light.geometry_safe && light.receiver_safe && light.fallback_safe {
        ShadowPath::DistanceField
    } else if light.refined_safe || (light.covered && light.geometry_safe && !light.important) {
        ShadowPath::Refined
    } else {
        ShadowPath::Polar
    }
}

fn plan_work(input: FrameInput, lights: &[LightInput], paths: &[ShadowPath]) -> Work {
    let mut cost = Work::default();
    let mut field = false;
    for (&light, &path) in lights.iter().zip(paths.iter()) {
        field |= path.uses_field();
        cost = cost.add(light_work(light, path));
    }
    if field {
        cost = cost.add(field_work(input));
    }
    cost
}

fn gain(base: Work, selected: Work) -> f64 {
    let base = base.bottleneck();
    if base > 0.0 {
        (base - selected.bottleneck()) / base
    } else {
        0.0
    }
}

#[derive(Clone, Copy, Default)]
struct History {
    id: Option<Uuid>,
    path: ShadowPath,
    pending: ShadowPath,
    pending_frames: u8,
}

pub(super) struct ShadowClassifier {
    history: [History; MAX_LIGHT_LIMIT],
}

impl Default for ShadowClassifier {
    fn default() -> Self {
        Self {
            history: [History::default(); MAX_LIGHT_LIMIT],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ViewHistoryKey {
    pub scene: Uuid,
    pub camera: Option<Uuid>,
    pub size: [u32; 2],
    pub clip: [u32; 4],
}

struct ViewHistory {
    key: Option<ViewHistoryKey>,
    used: u64,
    classifier: ShadowClassifier,
}

/// Histories are isolated per view without allocating when cameras switch.
/// LRU eviction loses only the optional optimization, never shadow correctness.
pub(super) struct ViewClassifiers {
    entries: [ViewHistory; 16],
    clock: u64,
}

impl Default for ViewClassifiers {
    fn default() -> Self {
        Self { entries: std::array::from_fn(|_| ViewHistory { key: None, used: 0, classifier: ShadowClassifier::default() }), clock: 0 }
    }
}

impl ViewClassifiers {
    pub fn reset(&mut self) { *self = Self::default(); }

    pub fn get(&mut self, key: ViewHistoryKey) -> &mut ShadowClassifier {
        self.clock = self.clock.saturating_add(1);
        let i = self.entries.iter().position(|e| e.key == Some(key))
            .or_else(|| self.entries.iter().position(|e| e.key.is_none()))
            .unwrap_or_else(|| self.entries.iter().enumerate().min_by_key(|(_, e)| e.used).unwrap().0);
        let entry = &mut self.entries[i];
        if entry.key != Some(key) {
            entry.key = Some(key);
            entry.classifier.reset();
        }
        entry.used = self.clock;
        &mut entry.classifier
    }
}

impl ShadowClassifier {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Fixed distance-field mode preserves eligibility/fallback safety but
    /// ignores the performance heuristic and frame transition history.
    pub fn classify_forced(&mut self, input: FrameInput, lights: &[LightInput]) -> ShadowPlan {
        let mut paths = [ShadowPath::Polar; MAX_LIGHT_LIMIT];
        for (path, light) in paths.iter_mut().zip(lights.iter().copied()) {
            *path = candidate(input, light);
        }
        self.reset();
        ShadowPlan::new(lights, paths)
    }

    /// Choose a bounded greedy subset of candidate lights. Sort implicitly
    /// by the biggest bottleneck saving in O(MAX_LIGHT_LIMIT²); evaluate the
    /// complete candidates too, so shared field startup can be amortized.
    pub fn classify(&mut self, input: FrameInput, lights: &[LightInput]) -> ShadowPlan {
        let lights = &lights[..lights.len().min(MAX_LIGHT_LIMIT)];
        let mut base = [ShadowPath::Polar; MAX_LIGHT_LIMIT];
        let mut candidates = base;
        for (i, &light) in lights.iter().enumerate() {
            candidates[i] = candidate(input, light);
            if candidates[i] == ShadowPath::Unshadowed {
                base[i] = ShadowPath::Unshadowed;
            }
            if self.history[i].id != Some(light.id) {
                self.history[i] = History {
                    id: Some(light.id),
                    ..Default::default()
                };
            }
        }
        self.history[lights.len()..].fill(History::default());
        let base_cost = plan_work(input, lights, &base);
        let active = self.history[..lights.len()]
            .iter()
            .any(|h| h.path.uses_field());

        // Charge field cost exactly once in each tentative plan. A prefix
        // with a temporary loss may still amortize startup with more lights.
        let mut prefix = base;
        let mut best = base;
        let mut best_cost = base_cost.bottleneck();
        let mut prefix_cost = base_cost;
        let mut field_started = false;
        let mut old_work = [Work::default(); MAX_LIGHT_LIMIT];
        let mut new_work = old_work;
        for (i, &light) in lights.iter().enumerate() {
            old_work[i] = light_work(light, base[i]);
            new_work[i] = light_work(light, candidates[i]);
        }
        for _ in lights {
            let mut next = None;
            let mut next_cost = f64::INFINITY;
            let mut next_work = Work::default();
            for i in 0..lights.len() {
                if candidates[i].uses_field() && prefix[i] != candidates[i] {
                    let mut work = prefix_cost.replacing(old_work[i], new_work[i]);
                    if !field_started {
                        work = work.add(field_work(input));
                    }
                    let cost = work.bottleneck();
                    if cost < next_cost {
                        next_cost = cost;
                        next_work = work;
                        next = Some(i);
                    }
                }
            }
            let Some(i) = next else { break };
            prefix[i] = candidates[i];
            prefix_cost = next_work;
            field_started = true;
            if next_cost < best_cost {
                best_cost = next_cost;
                best = prefix;
            }
        }
        let best_gain = gain(base_cost, plan_work(input, lights, &best));
        if best_gain < if active { KEEP_GAIN } else { ENTER_GAIN } {
            best = base;
        }
        let mut chosen = base;
        for i in 0..lights.len() {
            let h = &mut self.history[i];
            let target = best[i];
            // Quality/polar decisions are immediate. Only transitions into
            // a new distance-field path require consecutive observations.
            if !target.uses_field() {
                h.pending_frames = 0;
                h.path = target;
                h.pending = target;
            } else if h.path == target {
                h.pending_frames = 0;
            } else {
                if h.pending != target {
                    h.pending = target;
                    h.pending_frames = 0;
                }
                h.pending_frames = h.pending_frames.saturating_add(1);
                if h.pending_frames >= ENTER_FRAMES {
                    h.path = target;
                } else if h.path != candidates[i] {
                    // A changed safety class invalidates any previous route.
                    h.path = base[i];
                }
            }
            chosen[i] = h.path;
        }

        // Staggered hysteresis may leave too few lights to amortize a newly
        // generated field. Recheck the actual plan, not just the target.
        if gain(base_cost, plan_work(input, lights, &chosen)) < KEEP_GAIN {
            for i in 0..lights.len() {
                if chosen[i].uses_field() {
                    chosen[i] = base[i];
                    self.history[i].path = base[i];
                }
            }
        }
        ShadowPlan::new(lights, chosen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(cached: bool) -> FrameInput {
        FrameInput {
            supported: true,
            field_cached: cached,
            field_pixels: 1024 * 576,
            flood_dispatches: 11,
        }
    }

    fn simple(id: u128) -> LightInput {
        LightInput {
            id: Uuid::from_u128(id),
            affected_pixels: 1_000_000,
            candidate_edges: 4,
            projected_radius: 64.0,
            geometry_safe: true,
            receiver_safe: true,
            covered: true,
            fallback_safe: true,
            ..Default::default()
        }
    }

    #[test]
    fn forced_keeps_safety_and_indirect_dependency() {
        let mut classifier = ShadowClassifier::default();
        let lights = [
            simple(1),
            LightInput {
                needs_polar: true,
                ..simple(2)
            },
            LightInput {
                receiver_safe: false,
                ..simple(3)
            },
            LightInput {
                fallback_safe: false,
                ..simple(4)
            },
            LightInput {
                covered: false,
                ..simple(5)
            },
            LightInput {
                geometry_safe: false,
                ..simple(6)
            },
            LightInput {
                important: true,
                ..simple(7)
            },
            LightInput {
                no_blockers: true,
                ..simple(8)
            },
            LightInput {
                projected_radius: f32::NAN,
                ..simple(9)
            },
        ];
        let mut plan = classifier.classify_forced(frame(false), &lights);
        assert_eq!(
            &plan.paths[..9],
            &[
                ShadowPath::DistanceField,
                ShadowPath::DistanceField,
                ShadowPath::Refined,
                ShadowPath::Refined,
                ShadowPath::Polar,
                ShadowPath::Polar,
                ShadowPath::Polar,
                ShadowPath::Unshadowed,
                ShadowPath::Polar,
            ]
        );
        assert!(plan.needs_field);
        assert!(!plan.needs_polar(0));
        assert!(plan.needs_polar(1));
        assert!(plan.needs_polar(2));
        plan.fallback_to_polar();
        assert!(!plan.needs_field);
        assert!(plan.paths[..7].iter().all(|p| *p == ShadowPath::Polar));
        assert!(plan.needs_polar(0));
        assert_eq!(plan.paths[7], ShadowPath::Unshadowed);
        let plan = classifier.classify_forced(
            FrameInput {
                supported: false,
                ..frame(false)
            },
            &lights,
        );
        assert!(!plan.needs_field);
    }

    #[test]
    fn clipped_beam_is_hybrid_only_and_preserves_polar_row() {
        let mut classifier = ShadowClassifier::default();
        let light = LightInput { covered: false, refined_safe: true, ..simple(1) };
        let plan = classifier.classify_forced(frame(false), &[light]);
        assert_eq!(plan.paths[0], ShadowPath::Refined);
        assert!(plan.needs_polar(0));
    }

    #[test]
    fn cached_polar_work_is_not_charged_as_a_rebuild() {
        let light = simple(1);
        assert!(light_work(light, ShadowPath::Polar).cpu > 0.);
        assert_eq!(light_work(LightInput { polar_cached: true, ..light }, ShadowPath::Polar).cpu, 0.);
    }

    #[test]
    fn one_uncached_field_is_not_free() {
        let mut classifier = ShadowClassifier::default();
        for _ in 0..8 {
            let plan = classifier.classify(frame(false), &[simple(1)]);
            assert!(!plan.needs_field);
            assert_eq!(plan.paths[0], ShadowPath::Polar);
        }
    }

    #[test]
    fn field_startup_is_shared_and_switches_after_hysteresis() {
        let mut classifier = ShadowClassifier::default();
        let lights: [LightInput; 8] = std::array::from_fn(|i| simple(i as u128 + 1));
        for _ in 0..2 {
            assert!(!classifier.classify(frame(false), &lights).needs_field);
        }
        let plan = classifier.classify(frame(false), &lights);
        assert!(plan.needs_field);
        assert!(
            plan.paths[..8]
                .iter()
                .all(|p| *p == ShadowPath::DistanceField)
        );
        let mut changed = lights;
        changed[2].geometry_safe = false;
        assert_eq!(
            classifier.classify(frame(false), &changed).paths[2],
            ShadowPath::Polar
        );
    }

    #[test]
    fn overlay_rejection_cannot_reset_primary_hysteresis() {
        let mut histories = ViewClassifiers::default();
        let primary = ViewHistoryKey { scene: Uuid::from_u128(10), camera: Some(Uuid::from_u128(11)), size: [1280,720], clip: [0,0,1280,720] };
        let overlay = ViewHistoryKey { camera: Some(Uuid::from_u128(12)), size: [320,180], clip: [0,0,320,180], ..primary };
        let lights: [LightInput; 8] = std::array::from_fn(|i| simple(i as u128 + 1));
        let unsupported = FrameInput { supported: false, ..frame(false) };
        for i in 0..3 {
            assert_eq!(histories.get(primary).classify(frame(false), &lights).needs_field, i == 2);
            assert!(!histories.get(overlay).classify(unsupported, &lights).needs_field);
        }
        assert!(histories.get(primary).classify(frame(false), &lights).needs_field);
        histories.reset();
        assert!(!histories.get(primary).classify(frame(false), &lights).needs_field);
    }

    #[test]
    fn receiver_and_identity_changes_cannot_retain_an_unsafe_pure_path() {
        let mut classifier = ShadowClassifier::default();
        for _ in 0..3 {
            classifier.classify(frame(true), &[simple(1)]);
        }
        let current = classifier.classify(frame(true), &[simple(1)]);
        assert_eq!(current.paths[0], ShadowPath::DistanceField);
        let changed = classifier.classify(
            frame(true),
            &[LightInput {
                receiver_safe: false,
                ..simple(1)
            }],
        );
        assert_ne!(changed.paths[0], ShadowPath::DistanceField);
        let replacement = classifier.classify(frame(true), &[simple(2)]);
        assert_eq!(replacement.paths[0], ShadowPath::Polar);
    }

    #[test]
    fn field_cost_only_once_and_no_consumers_no_field() {
        let paths = [ShadowPath::DistanceField; MAX_LIGHT_LIMIT];
        let lights = [simple(1), simple(2)];
        let cold = plan_work(frame(false), &lights, &paths);
        let warm = plan_work(frame(true), &lights, &paths);
        assert_eq!(cold.gpu - warm.gpu, field_work(frame(false)).gpu);
        let mut classifier = ShadowClassifier::default();
        assert!(!classifier.classify(frame(false), &[]).needs_field);
    }
}
