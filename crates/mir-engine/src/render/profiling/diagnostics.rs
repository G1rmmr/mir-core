//! Bounded per-frame detail emitted only while a renderer is being inspected.

use super::super::{
    FrameStats,
    graph::{Attachment, Effect, PassKind, Plan, Scale},
};

/// A submitted render frame and its recorded camera views.
pub struct RenderFrame {
    /// Render sequence number shared with the normal profiler.
    pub frame: u64,
    /// Whether this device can timestamp GPU passes.
    pub timestamps_supported: bool,
    /// Camera graphs in execution order, followed by composition when present.
    pub views: Vec<RenderView>,
}

/// One compiled view or composition graph.
pub struct RenderView {
    /// Camera ID when the authored view has one.
    pub camera: Option<uuid::Uuid>,
    /// Whether this is the final camera composition graph.
    pub composition: bool,
    /// Passes in graph execution order.
    pub passes: Vec<RenderPass>,
    /// Transient allocation intervals in this graph.
    pub targets: Vec<TargetLifetime>,
    /// Draw and binding counts for this view.
    pub draws: FrameStats,
    /// World quad instances submitted as candidates before GPU culling.
    pub instances_before: Option<u32>,
    /// World quad instances after GPU culling, or the direct count.
    pub instances_after: Option<u32>,
    /// Whether visibility used indirect arguments.
    pub indirect: bool,
    /// Bindless route or the reason this view used regular groups.
    pub textures: TexturePath,
    /// Whether GPU data for this view is still pending.
    pub gpu_pending: bool,
    /// Whether a scheduled GPU readback failed.
    pub gpu_failed: bool,
}

/// One compiled graph step.
pub struct RenderPass {
    /// Human-readable name of the graph step.
    pub name: String,
    /// Zero-based producer steps this pass reads from.
    pub dependencies: Vec<u8>,
    /// CPU encoding time. Absent when this step was skipped or only groups subviews.
    pub cpu_ms: Option<f64>,
    /// GPU timestamp interval. Absent when not available for this step.
    pub gpu_ms: Option<f64>,
}

/// One lifetime of a reusable transient slot.
pub struct TargetLifetime {
    /// Quarter-resolution slot, otherwise full resolution.
    pub quarter: bool,
    /// Slot number in its size class.
    pub slot: u8,
    /// Zero-based writer step.
    pub first: u8,
    /// Zero-based last reader, or the step count for an exported target.
    pub last: u8,
}

/// How the view selected sprite textures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexturePath {
    /// Texture arrays supplied at least one draw.
    Bindless,
    /// Texture arrays were not requested.
    Disabled,
    /// The device or pipeline did not support the texture table.
    Unsupported,
    /// The resident texture set exceeded the view's table capacity.
    SlotLimit,
    /// There were no adjacent compatible sprite batches to merge.
    NoCompatibleRuns,
    /// The graph composes already rendered views.
    Composition,
}

/// Completed asynchronous GPU information for one view of a frame.
pub struct ViewReadback {
    /// Render sequence number.
    pub frame: u64,
    /// Zero-based view index within the frame.
    pub view: usize,
    /// Timed graph steps with their GPU intervals.
    pub timings: Vec<(usize, Option<f64>)>,
    /// Visible world quad count, when the view recorded an indirect readback.
    pub instances_after: Option<u32>,
    /// Whether the mapped buffer failed.
    pub failed: bool,
}

impl RenderView {
    pub(in crate::render) fn plan(
        plan: &Plan,
        camera: Option<uuid::Uuid>,
        composition: bool,
    ) -> Self {
        let mut targets = Vec::new();
        let passes = plan
            .steps
            .iter()
            .enumerate()
            .map(|(first, step)| {
                for (target, &last) in step.writes.iter().zip(&step.write_ends) {
                    if let Attachment::Slot { scale, index } = target {
                        targets.push(TargetLifetime {
                            quarter: *scale == Scale::Quarter,
                            slot: *index,
                            first: first as u8,
                            last,
                        });
                    }
                }
                RenderPass {
                    name: pass_name(step.kind),
                    dependencies: step.dependencies.to_vec(),
                    cpu_ms: None,
                    gpu_ms: None,
                }
            })
            .collect();
        Self {
            camera,
            composition,
            passes,
            targets,
            draws: FrameStats::default(),
            instances_before: None,
            instances_after: None,
            indirect: false,
            textures: if composition {
                TexturePath::Composition
            } else {
                TexturePath::Disabled
            },
            gpu_pending: false,
            gpu_failed: false,
        }
    }

    /// Apply GPU data already matched to the frame and view by the caller.
    pub fn apply_readback(&mut self, readback: ViewReadback) {
        self.gpu_pending = false;
        self.gpu_failed = readback.failed;
        if readback.instances_after.is_some() {
            self.instances_after = readback.instances_after;
        }
        // A graph node (e.g. directional radiance cascades) may contain multiple
        // physical GPU passes. Sum valid intervals; an invalid interval invalidates
        // the aggregate rather than silently reporting a partial duration.
        let mut seen = [false; 64];
        for (step, time) in readback.timings {
            if let (Some(pass), Some(seen)) = (self.passes.get_mut(step), seen.get_mut(step)) {
                pass.gpu_ms = if *seen {
                    pass.gpu_ms.zip(time).map(|(a, b)| a + b)
                } else {
                    time
                };
                *seen = true;
            }
        }
    }
}

fn pass_name(kind: PassKind) -> String {
    match kind {
        PassKind::ReflectionMip(level) => format!("Reflection mip {level}"),
        PassKind::View(index) => format!("Camera view {}", index + 1),
        PassKind::Filter(Effect::Authored(index)) => format!("Post effect {}", index + 1),
        PassKind::Filter(effect) => format!("{effect:?}"),
        PassKind::Visibility => "Visibility".into(),
        PassKind::DistanceField => "JFA distance field".into(),
        PassKind::DistanceDebug => "JFA debug view".into(),
        PassKind::RadianceCascades => "Radiance cascades".into(),
        PassKind::Reflection => "Reflection source".into(),
        PassKind::World => "World".into(),
        PassKind::Overlay => "Scanlines and grain".into(),
        PassKind::Hud => "Game controls".into(),
        PassKind::Compose => "Camera composition".into(),
        PassKind::PresentCopy => "Presentation copy".into(),
    }
}
