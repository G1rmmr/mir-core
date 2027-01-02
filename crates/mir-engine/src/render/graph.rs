//! Small render graphs for a view and for the composition of completed views.

use arrayvec::ArrayVec;

// At most seven reflection mip versions, eight authored effects and the
// renderer's fixed world, bloom, camera, overlay and presentation passes.
const MAX_PASSES: usize = 32;
const MAX_RESOURCES: usize = MAX_PASSES + 8;
const MAX_LINKS: usize = 6;
const VIEW_CACHE_SIZE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scale {
    Full,
    Quarter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Storage {
    SceneInputs,
    DistanceField,
    RadianceField,
    VisibleInstances,
    ViewportHistory,
    ViewColor,
    PresentColor,
    Depth,
    ReflectionMip(u8),
    CameraColor(u8),
    Transient(Scale),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attachment {
    Fixed(Storage),
    Slot { scale: Scale, index: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    BloomExtract,
    BloomHorizontal,
    BloomVertical,
    BloomCombine,
    Fxaa,
    CameraColor,
    CameraBlurX,
    CameraBlurY,
    Authored(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PassKind {
    Visibility,
    DistanceField,
    DistanceDebug,
    RadianceCascades,
    Reflection,
    ReflectionMip(u8),
    World,
    Filter(Effect),
    Overlay,
    Hud,
    View(u8),
    Compose,
    PresentCopy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Resource(usize);

struct Node {
    kind: PassKind,
    reads: ArrayVec<Resource, MAX_LINKS>,
    writes: ArrayVec<Resource, MAX_LINKS>,
}

#[derive(Clone)]
pub(super) struct Step {
    pub kind: PassKind,
    pub reads: ArrayVec<Attachment, MAX_LINKS>,
    pub writes: ArrayVec<Attachment, MAX_LINKS>,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub dependencies: ArrayVec<u8, MAX_LINKS>,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub write_ends: ArrayVec<u8, MAX_LINKS>,
}

#[derive(Clone)]
pub(super) struct Plan {
    pub steps: ArrayVec<Step, MAX_PASSES>,
    pub full_slots: usize,
    pub quarter_slots: usize,
}

#[derive(Default)]
struct Graph {
    resources: ArrayVec<(Storage, bool), MAX_RESOURCES>,
    nodes: ArrayVec<Node, MAX_PASSES>,
}

impl Graph {
    fn resource(&mut self, storage: Storage, imported: bool) -> Resource {
        let resource = Resource(self.resources.len());
        self.resources.push((storage, imported));
        resource
    }

    fn import(&mut self, storage: Storage) -> Resource {
        debug_assert!(!matches!(storage, Storage::Transient(_)));
        self.resource(storage, true)
    }

    fn add<const N: usize>(
        &mut self,
        kind: PassKind,
        reads: &[Resource],
        outputs: [Storage; N],
    ) -> [Resource; N] {
        let writes = outputs.map(|storage| self.resource(storage, false));
        self.nodes.push(Node {
            kind,
            reads: reads.iter().copied().collect(),
            writes: writes.into_iter().collect(),
        });
        writes
    }

    fn write(&mut self, kind: PassKind, reads: &[Resource], storage: Storage) -> Resource {
        self.add(kind, reads, [storage])[0]
    }

    fn compile(&self, output: Resource) -> Result<Plan, String> {
        let mut writers = [None; MAX_RESOURCES];
        for (id, node) in self.nodes.iter().enumerate() {
            for &resource in &node.writes {
                if self.resources[resource.0].1 || writers[resource.0].replace(id).is_some() {
                    return Err(format!(
                        "render graph: {:?} writes a resource with another owner ({resource:?})",
                        node.kind
                    ));
                }
            }
        }
        let mut order = ArrayVec::new();
        self.visit(output, &writers, &mut [Visit::New; MAX_PASSES], &mut order)?;

        let mut last_use = [0; MAX_RESOURCES];
        for (position, &id) in order.iter().enumerate() {
            let node = &self.nodes[id];
            for resource in node.reads.iter().chain(&node.writes) {
                last_use[resource.0] = position;
            }
        }
        // A transient export stays alive beyond the last encoder step.
        last_use[output.0] = order.len();
        let mut attachments = [Attachment::Fixed(Storage::SceneInputs); MAX_RESOURCES];
        for (attachment, &(storage, _)) in attachments.iter_mut().zip(&self.resources) {
            *attachment = Attachment::Fixed(storage);
        }
        let (mut full_slots, mut quarter_slots) = (ArrayVec::new(), ArrayVec::new());
        let mut steps = ArrayVec::new();
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut positions = [0; MAX_PASSES];
        for (position, id) in order.into_iter().enumerate() {
            let node = &self.nodes[id];
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            let dependencies = {
                positions[id] = position as u8;
                let mut parents = ArrayVec::new();
                for parent in node.reads.iter().filter_map(|r| writers[r.0]) {
                    let parent = positions[parent];
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                parents
            };
            for &resource in &node.writes {
                let Storage::Transient(scale) = self.resources[resource.0].0 else {
                    continue;
                };
                let slots = match scale {
                    Scale::Full => &mut full_slots,
                    Scale::Quarter => &mut quarter_slots,
                };
                let index = reserve_slot(slots, position, last_use[resource.0]);
                attachments[resource.0] = Attachment::Slot {
                    scale,
                    index: index as u8,
                };
            }
            steps.push(Step {
                kind: node.kind,
                reads: node
                    .reads
                    .iter()
                    .map(|resource| attachments[resource.0])
                    .collect(),
                writes: node
                    .writes
                    .iter()
                    .map(|resource| attachments[resource.0])
                    .collect(),
                #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                dependencies,
                #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                write_ends: node.writes.iter().map(|r| last_use[r.0] as u8).collect(),
            });
        }
        Ok(Plan {
            steps,
            full_slots: full_slots.len(),
            quarter_slots: quarter_slots.len(),
        })
    }

    fn visit(
        &self,
        resource: Resource,
        writers: &[Option<usize>],
        visits: &mut [Visit],
        order: &mut ArrayVec<usize, MAX_PASSES>,
    ) -> Result<(), String> {
        let id = match writers[resource.0] {
            Some(id) => id,
            None if self.resources[resource.0].1 => return Ok(()),
            None => {
                return Err(format!(
                    "render graph: missing producer for {:?} ({resource:?})",
                    self.resources[resource.0].0
                ));
            }
        };
        let node = &self.nodes[id];
        match visits[id] {
            Visit::Done => return Ok(()),
            Visit::Active => {
                return Err(format!(
                    "render graph: cycle at {:?} ({resource:?})",
                    node.kind
                ));
            }
            Visit::New => {}
        }
        visits[id] = Visit::Active;
        for &input in &node.reads {
            self.visit(input, writers, visits, order)
                .map_err(|error| format!("{error}, required by {:?}", node.kind))?;
        }
        visits[id] = Visit::Done;
        order.push(id);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Visit {
    New,
    Active,
    Done,
}

fn reserve_slot(slots: &mut ArrayVec<usize, MAX_RESOURCES>, first: usize, last: usize) -> usize {
    // Reads and writes of the same pass overlap, even if both end at this pass.
    if let Some(index) = slots.iter().position(|&prior_end| prior_end < first) {
        slots[index] = last;
        index
    } else {
        let index = slots.len();
        slots.push(last);
        index
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CameraFilter {
    Neutral,
    Color,
    Blur,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Visibility {
    Direct,
    Resident,
    Cull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ViewKey {
    pub visibility: Visibility,
    pub distance_field: bool,
    pub distance_cached: bool,
    pub distance_debug: bool,
    pub radiance_cascades: bool,
    pub radiance_cached: bool,
    pub reflection_levels: u8,
    pub bloom: bool,
    pub fxaa: bool,
    pub camera: CameraFilter,
    pub authored: u8,
    pub overlay: bool,
    pub hud: bool,
    pub copy_to_output: bool,
}

impl ViewKey {
    pub(super) fn compile(self) -> Result<Plan, String> {
        use PassKind::*;
        let full = Storage::Transient(Scale::Full);
        let quarter = Storage::Transient(Scale::Quarter);
        let output = Storage::ViewColor;
        let mut graph = Graph::default();
        let scene = graph.import(Storage::SceneInputs);
        let history = graph.import(Storage::ViewportHistory);
        let mut world_inputs = ArrayVec::<_, MAX_LINKS>::from_iter([scene, history]);
        match self.visibility {
            self::Visibility::Direct => {}
            self::Visibility::Resident => world_inputs.push(graph.import(Storage::VisibleInstances)),
            self::Visibility::Cull => world_inputs.push(graph.write(Visibility, &[scene], Storage::VisibleInstances)),
        }
        let distance_field = if self.distance_field { Some(graph.write(DistanceField, &[scene], Storage::DistanceField)) } else if self.distance_cached { Some(graph.import(Storage::DistanceField)) } else { None };
        if let Some(field) = distance_field { world_inputs.push(field); }
        if self.radiance_cascades {
            world_inputs.push(graph.write(RadianceCascades, &[scene], Storage::RadianceField));
        } else if self.radiance_cached {
            world_inputs.push(graph.import(Storage::RadianceField));
        }
        if self.reflection_levels > 0 {
            let [mut mip, _] = graph.add(
                Reflection,
                &world_inputs,
                [Storage::ReflectionMip(0), Storage::Depth],
            );
            for index in 1..self.reflection_levels {
                mip = graph.write(ReflectionMip(index), &[mip], Storage::ReflectionMip(index));
            }
            world_inputs.push(mip);
        }

        let mut effects = ArrayVec::<_, MAX_PASSES>::new();
        if self.bloom {
            effects.push(Effect::BloomCombine);
        }
        if self.fxaa {
            effects.push(Effect::Fxaa);
        }
        match self.camera {
            CameraFilter::Neutral => {}
            CameraFilter::Color => effects.push(Effect::CameraColor),
            CameraFilter::Blur => effects.extend([Effect::CameraBlurX, Effect::CameraBlurY]),
        }
        effects.extend((0..self.authored).map(Effect::Authored));
        let world_target = if effects.is_empty() { output } else { full };
        let (mut color, emission) = if self.bloom {
            let [color, emission, _] =
                graph.add(World, &world_inputs, [world_target, full, Storage::Depth]);
            (color, Some(emission))
        } else {
            let [color, _] = graph.add(World, &world_inputs, [world_target, Storage::Depth]);
            (color, None)
        };
        let bloom = emission.map(|emission| {
            let extracted = graph.write(Filter(Effect::BloomExtract), &[emission], quarter);
            let horizontal = graph.write(Filter(Effect::BloomHorizontal), &[extracted], quarter);
            graph.write(Filter(Effect::BloomVertical), &[horizontal], quarter)
        });
        for (index, &effect) in effects.iter().enumerate() {
            let inputs = [color, bloom.unwrap_or(color)];
            let inputs = &inputs[..if effect == Effect::BloomCombine { 2 } else { 1 }];
            let target = if index + 1 == effects.len() {
                output
            } else {
                full
            };
            color = graph.write(Filter(effect), inputs, target);
        }
        if self.overlay {
            color = graph.write(Overlay, &[color], output);
        }
        if self.hud {
            [color, _] = graph.add(Hud, &[color, history], [output, Storage::Depth]);
        }
        if self.distance_debug
            && let Some(field) = distance_field
        {
            color = graph.write(DistanceDebug, &[color, field], output);
        }
        if self.copy_to_output {
            color = graph.write(PresentCopy, &[color], Storage::PresentColor);
        }
        graph.compile(color)
    }
}

/// The effect chain uses the same temporary attachments with or without world
/// visibility, reflection, HUD, or presentation passes.
#[cfg(feature = "post-fx")]
pub(super) fn post_filter_slots(
    bloom: bool,
    fxaa: bool,
    camera: CameraFilter,
    authored: u8,
) -> Result<(usize, usize, usize), String> {
    let plan = ViewKey {
        visibility: Visibility::Direct,
        distance_field: false,
        distance_cached: false,
        distance_debug: false,
        radiance_cascades: false,
        radiance_cached: false,
        reflection_levels: 0,
        bloom,
        fxaa,
        camera,
        authored,
        overlay: false,
        hud: false,
        copy_to_output: false,
    }.compile()?;
    Ok((plan.full_slots, plan.quarter_slots, plan.steps.len()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CompositionKey {
    pub views: u8,
    pub copy_to_output: bool,
}

impl CompositionKey {
    fn compile(self) -> Result<Plan, String> {
        let mut graph = Graph::default();
        let scene = graph.import(Storage::SceneInputs);
        let history = graph.import(Storage::ViewportHistory);
        let views: ArrayVec<_, 4> = (0..self.views)
            .map(|index| {
                graph.write(
                    PassKind::View(index),
                    &[scene, history],
                    Storage::CameraColor(index),
                )
            })
            .collect();
        let mut output = graph.write(PassKind::Compose, &views, Storage::ViewColor);
        if self.copy_to_output {
            output = graph.write(PassKind::PresentCopy, &[output], Storage::PresentColor);
        }
        graph.compile(output)
    }
}

pub(super) struct Cache {
    views: Box<[Option<(ViewKey, Plan)>; VIEW_CACHE_SIZE]>,
    next_view: usize,
    composition: Option<(CompositionKey, Plan)>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            views: Box::new(std::array::from_fn(|_| None)),
            next_view: 0,
            composition: None,
        }
    }
}

impl Cache {
    pub(super) fn view(&mut self, key: ViewKey) -> Result<Plan, String> {
        if let Some((_, plan)) = self
            .views
            .iter()
            .flatten()
            .find(|(old_key, _)| *old_key == key)
        {
            return Ok(plan.clone());
        }
        let plan = key.compile()?;
        self.views[self.next_view] = Some((key, plan.clone()));
        self.next_view = (self.next_view + 1) % self.views.len();
        Ok(plan)
    }

    pub(super) fn composition(&mut self, key: CompositionKey) -> Result<Plan, String> {
        if let Some((old_key, plan)) = &self.composition
            && *old_key == key
        {
            return Ok(plan.clone());
        }
        let plan = key.compile()?;
        self.composition = Some((key, plan.clone()));
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view_key() -> ViewKey {
        ViewKey {
            visibility: Visibility::Direct,
            reflection_levels: 0,
            distance_field: false,
            distance_cached: false,
            distance_debug: false,
            radiance_cascades: false,
            radiance_cached: false,
            bloom: false,
            fxaa: false,
            camera: CameraFilter::Neutral,
            authored: 0,
            overlay: false,
            hud: false,
            copy_to_output: false,
        }
    }

    #[cfg(feature = "post-fx")]
    #[test]
    fn deployment_filter_slots_cover_toggles_and_combinations() {
        use CameraFilter::{Blur, Color, Neutral};
        assert_eq!(post_filter_slots(false, false, Neutral, 0).unwrap(), (0, 0, 1));
        assert_eq!(post_filter_slots(false, true, Neutral, 0).unwrap(), (1, 0, 2));
        assert_eq!(post_filter_slots(true, false, Neutral, 0).unwrap(), (2, 2, 5));
        let authored_limit = crate::material::MAX_POST_EFFECTS as u8;
        let (full, quarter, steps) = post_filter_slots(true, true, Blur, authored_limit).unwrap();
        for bloom in [false, true] {
            for fxaa in [false, true] {
                for camera in [Neutral, Color, Blur] {
                    for authored in 0..=authored_limit {
                        let plan = ViewKey {
                            visibility: Visibility::Cull,
                            distance_cached: true,
                            radiance_cached: true,
                            reflection_levels: 7,
                            bloom,
                            fxaa,
                            camera,
                            authored,
                            overlay: true,
                            hud: true,
                            copy_to_output: true,
                            ..view_key()
                        }.compile().unwrap();
                        let filters = plan.steps.iter()
                            .filter(|step| matches!(step.kind, PassKind::Filter(_))).count();
                        assert!(filters < steps); // Includes the world pass.
                        assert!(plan.full_slots <= full);
                        assert!(plan.quarter_slots <= quarter);
                    }
                }
            }
        }
    }

    #[test]
    fn visibility_precedes_world_and_reflection_and_reuses_resident_output() {
        let mut key = ViewKey { visibility: Visibility::Cull, reflection_levels: 2, ..view_key() };
        let plan = key.compile().unwrap();
        let visible = Attachment::Fixed(Storage::VisibleInstances);
        assert_eq!(plan.steps[0].kind, PassKind::Visibility);
        assert_eq!(plan.steps[0].writes.as_slice(), &[visible]);
        for kind in [PassKind::World, PassKind::Reflection] {
            assert!(plan.steps.iter().find(|pass| pass.kind == kind).unwrap().reads.contains(&visible));
        }
        key.visibility = Visibility::Resident;
        let plan = key.compile().unwrap();
        assert_eq!(plan.steps[0].kind, PassKind::Reflection);
        assert!(plan.steps[0].reads.contains(&visible));
    }

    #[test]
    fn cached_distance_is_imported_for_world_and_debug_without_flood() {
        let plan = ViewKey { distance_cached: true, distance_debug: true, ..view_key() }.compile().unwrap();
        assert!(!plan.steps.iter().any(|p| p.kind == PassKind::DistanceField));
        for kind in [PassKind::World, PassKind::DistanceDebug] {
            assert!(plan.steps.iter().find(|p| p.kind == kind).unwrap().reads.contains(&Attachment::Fixed(Storage::DistanceField)));
        }
    }

    #[test]
    fn cached_radiance_is_imported_for_world_and_reflection() {
        let plan = ViewKey { radiance_cached: true, reflection_levels: 1, ..view_key() }.compile().unwrap();
        assert!(!plan.steps.iter().any(|p| p.kind == PassKind::RadianceCascades));
        for kind in [PassKind::World, PassKind::Reflection] {
            assert!(plan.steps.iter().find(|p| p.kind == kind).unwrap().reads.contains(&Attachment::Fixed(Storage::RadianceField)));
        }
    }

    #[test]
    fn graph_culls_unused_passes_and_never_aliases_read_write_pairs() {
        let mut graph = Graph::default();
        let input = graph.import(Storage::SceneInputs);
        let full = Storage::Transient(Scale::Full);
        let quarter = Storage::Transient(Scale::Quarter);
        let first = graph.write(PassKind::World, &[input], full);
        graph.write(PassKind::Overlay, &[first], full);
        let second = graph.write(PassKind::Filter(Effect::Fxaa), &[first], full);
        let third = graph.write(PassKind::Filter(Effect::CameraBlurX), &[second], full);
        let final_color = graph.write(PassKind::Filter(Effect::CameraBlurY), &[third], quarter);
        let plan = graph.compile(final_color).unwrap();
        assert_eq!(plan.steps.len(), 4);
        assert_eq!(plan.full_slots, 2);
        assert_eq!(plan.quarter_slots, 1);
        assert_eq!(plan.steps[0].writes, plan.steps[2].writes);
        assert_ne!(plan.steps[1].writes, plan.steps[1].reads);
        assert_ne!(plan.steps[2].writes, plan.steps[3].writes);
    }

    #[test]
    fn graph_reports_missing_writers_cycles_and_duplicate_ownership() {
        let mut graph = Graph::default();
        let missing = graph.resource(Storage::ViewColor, false);
        let output = graph.write(PassKind::Hud, &[missing], Storage::ViewColor);
        assert!(
            graph
                .compile(output)
                .err()
                .unwrap()
                .contains("missing producer")
        );
        graph.nodes.push(Node {
            kind: PassKind::World,
            reads: [output].into_iter().collect(),
            writes: [missing].into_iter().collect(),
        });
        assert!(graph.compile(output).err().unwrap().contains("cycle"));
        graph.nodes.push(Node {
            kind: PassKind::Overlay,
            reads: ArrayVec::new(),
            writes: [missing].into_iter().collect(),
        });
        assert!(
            graph
                .compile(output)
                .err()
                .unwrap()
                .contains("another owner")
        );
    }

    #[test]
    fn active_view_plan_reuses_emission_after_extraction_and_preserves_order() {
        let key = ViewKey {
            visibility: self::Visibility::Direct,
            reflection_levels: 3,
            distance_field: false,
            distance_cached: false,
            distance_debug: false,
            radiance_cascades: false,
            radiance_cached: false,
            bloom: true,
            fxaa: true,
            camera: CameraFilter::Blur,
            authored: 2,
            overlay: true,
            hud: true,
            copy_to_output: true,
        };
        use PassKind::*;
        let plan = key.compile().unwrap();
        assert_eq!(
            plan.steps.iter().map(|step| step.kind).collect::<Vec<_>>(),
            [
                Reflection,
                ReflectionMip(1),
                ReflectionMip(2),
                World,
                Filter(Effect::BloomExtract),
                Filter(Effect::BloomHorizontal),
                Filter(Effect::BloomVertical),
                Filter(Effect::BloomCombine),
                Filter(Effect::Fxaa),
                Filter(Effect::CameraBlurX),
                Filter(Effect::CameraBlurY),
                Filter(Effect::Authored(0)),
                Filter(Effect::Authored(1)),
                Overlay,
                Hud,
                PresentCopy,
            ]
        );
        assert_eq!(plan.full_slots, 2);
        assert_eq!(plan.quarter_slots, 2);
        assert_eq!(plan.steps[3].writes[1], plan.steps[7].writes[0]);
        assert_ne!(plan.steps[3].writes[0], plan.steps[7].writes[0]);
    }

    #[test]
    fn gpu_light_fields_precede_reflections_and_world_at_maximum_graph_size() {
        let key = ViewKey {
            visibility: self::Visibility::Cull,
            distance_field: true,
            distance_cached: false,
            distance_debug: true,
            radiance_cascades: true,
            radiance_cached: false,
            reflection_levels: 7,
            bloom: true,
            fxaa: true,
            camera: CameraFilter::Blur,
            authored: 8,
            overlay: true,
            hud: true,
            copy_to_output: true,
        };
        let plan = key.compile().unwrap();
        let index = |kind| plan.steps.iter().position(|step| step.kind == kind).unwrap();
        for kind in [PassKind::DistanceField, PassKind::RadianceCascades] {
            assert!(index(kind) < index(PassKind::Reflection));
            assert!(index(kind) < index(PassKind::World));
        }
    }

    #[test]
    fn plans_are_cached_and_camera_outputs_never_alias_transients() {
        let mut cache = Cache::default();
        let neutral = view_key();
        let first = cache.view(neutral).unwrap();
        assert_eq!(first.full_slots, 0);
        let color = cache
            .view(ViewKey {
                camera: CameraFilter::Color,
                ..neutral
            })
            .unwrap();
        assert_eq!(color.full_slots, 1);
        let insertion = cache.next_view;
        assert_eq!(cache.view(neutral).unwrap().full_slots, first.full_slots);
        assert_eq!(cache.next_view, insertion);
        let key = CompositionKey {
            views: 2,
            copy_to_output: true,
        };
        let composition = cache.composition(key).unwrap();
        assert_eq!(
            cache.composition(key).unwrap().steps.len(),
            composition.steps.len()
        );
        assert_eq!(
            composition
                .steps
                .iter()
                .map(|step| step.kind)
                .collect::<Vec<_>>(),
            [
                PassKind::View(0),
                PassKind::View(1),
                PassKind::Compose,
                PassKind::PresentCopy,
            ]
        );
        assert_eq!(
            composition.steps[2].reads.as_slice(),
            [
                Attachment::Fixed(Storage::CameraColor(0)),
                Attachment::Fixed(Storage::CameraColor(1)),
            ]
        );
        assert_eq!(composition.full_slots, 0);
    }
}
