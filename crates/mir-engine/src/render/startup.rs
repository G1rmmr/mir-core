//! Built-in pipeline preparation. Packaged games reserve all reachable variants
//! before play. Standalone/editor rendering can additionally fill missing slots.
use super::{PrimitiveBlend, PrimitivePipelines, blend_bit, primitive_pipeline};
use crate::{BlendMode, Project};

#[derive(Default, Clone, Copy)]
pub(super) struct PipelineNeeds {
    pub(super) sprites: u8,
    pub(super) msdf: u8,
    pub(super) lighting: bool,
    pub(super) water: bool,
    pub(super) overlays: bool,
    pub(super) controls: bool,
}

impl PipelineNeeds {
    pub(super) const ALL: Self = Self {
        sprites: 0, // MaterialPipelines::new already prepared the requested modes.
        msdf: 0,
        lighting: true,
        water: true,
        overlays: true,
        controls: true,
    };

    pub(super) fn package(project: &Project) -> Self {
        let mut needs = Self::default();
        let alpha = blend_bit(BlendMode::Alpha);
        for scene in project.scenes() {
            if !scene.tiles.is_empty() {
                needs.sprites |= alpha;
            }
        }
        // Include inactive scenes, pooled rows and prefabs, even if the first
        // camera cannot see them. Bloom can be toggled by the in-game settings.
        let entities = project.scenes().flat_map(|s| &s.entities).chain(
            project
                .prefabs
                .values()
                .filter(|p| p.spawnable())
                .flat_map(|p| &p.entities),
        );
        for entity in entities {
            needs.lighting |= entity.light.is_some();
            needs.controls |= entity.ui.is_some();
            needs.overlays |= entity.scanlines || entity.film_grain;
            needs.water |= entity.water.is_some();
            if entity.emitter.is_some() || entity.water.is_some() {
                needs.sprites |= alpha;
            }
            if let Some(visual) = &entity.visual
                && (entity.ui.is_none() || entity.emitter.is_some())
            {
                needs.sprites |= alpha | blend_bit(visual.blend);
            }
        }
        needs
    }
}

#[derive(Clone)]
pub(super) struct LightingPipelines {
    pub(super) direct: wgpu::RenderPipeline,
    #[cfg(feature = "post-fx")]
    pub(super) emissive: wgpu::RenderPipeline,
}

pub(super) fn parallel_enabled(_device: &wgpu::Device) -> bool {
    #[cfg(all(windows, feature = "post-fx", feature = "zero-alloc"))]
    {
        // Externally supplied devices can share a DXC instance. Keep it on the caller thread.
        std::env::var_os("MIR_DX12_PARALLEL").as_deref() != Some("0".as_ref())
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
            && _device.dx12_uses_fxc()
    }
    #[cfg(not(all(windows, feature = "post-fx", feature = "zero-alloc")))]
    false
}

// Join before touching error scopes or returning a pipeline set. Never spawn
// during steady-state rendering. Keep the calling thread busy on the other PSO.
#[cfg(all(windows, feature = "post-fx"))]
pub(super) fn pair<T: Send>(
    parallel: bool,
    a: impl FnOnce() -> T,
    b: impl Fn() -> T + Sync,
) -> (T, T) {
    if parallel {
        return std::thread::scope(|scope| {
            match std::thread::Builder::new().spawn_scoped(scope, &b) {
                Ok(other) => (
                    a(),
                    other
                        .join()
                        .unwrap_or_else(|err| std::panic::resume_unwind(err)),
                ),
                Err(_) => (a(), b()),
            }
        });
    }
    (a(), b())
}

#[cfg(all(not(windows), feature = "post-fx"))]
pub(super) fn pair<T>(_: bool, a: impl FnOnce() -> T, b: impl FnOnce() -> T) -> (T, T) {
    (a(), b())
}

impl PrimitivePipelines {
    pub(super) fn prepare_world(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        needs: PipelineNeeds,
        parallel: bool,
    ) {
        if needs.sprites != 0 {
            self.sprites
                .ensure_builtin(device, layout, format, needs.sprites, parallel);
        }
        if needs.msdf != 0 {
            self.msdf
                .ensure_builtin(device, layout, format, needs.msdf, parallel);
        }
        let build = |entry, blend, emission| {
            primitive_pipeline(
                device,
                layout,
                &self.sprites.shader,
                format,
                entry,
                blend,
                emission,
            )
        };
        if needs.lighting && self.lighting.is_none() {
            let direct = || build("fs_light", PrimitiveBlend::DirectLight, false);
            #[cfg(feature = "post-fx")]
            let (direct, emissive) = pair(parallel, direct, || {
                build("fs_light_lit", PrimitiveBlend::DirectLight, true)
            });
            #[cfg(not(feature = "post-fx"))]
            let direct = direct();
            self.lighting = Some(LightingPipelines {
                direct,
                #[cfg(feature = "post-fx")]
                emissive,
            });
        }
        if needs.water && self.water_capture_mask.is_none() {
            self.water_capture_mask = Some(build(
                "fs_water_mask",
                PrimitiveBlend::Sprite(BlendMode::Alpha),
                false,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entity, UiKind};

    #[test]
    fn hud_only_skips_world_and_optional_passes() {
        let mut project = Project::new("Only labels".into(), "empty").unwrap();
        project.scene.entities = vec![Entity::ui_control(UiKind::Label, [0.; 3])];
        let needs = PipelineNeeds::package(&project);
        assert_eq!((needs.sprites, needs.msdf), (0, 0));
        assert!(needs.controls);
        assert!(!needs.water && !needs.lighting && !needs.overlays);
    }

    #[test]
    fn spawnable_content_reserves_modes_and_optional_passes() {
        let mut project = Project::new("Later content".into(), "empty").unwrap();
        project.scene.entities.clear();
        let mut entity = Entity::sprite("Light", [0.; 3], [1.; 3], [1.; 4]);
        entity.visual.as_mut().unwrap().blend = BlendMode::Multiply;
        entity.light = Some(Default::default());
        entity.film_grain = true;
        entity.water = Some(0.5);
        let id = entity.id;
        project.prefabs.insert(
            id,
            crate::prefab::Prefab {
                id,
                name: "Later".into(),
                max_instances: 0,
                entities: vec![entity],
            },
        );
        assert!(!PipelineNeeds::package(&project).lighting);
        project.prefabs.get_mut(&id).unwrap().max_instances = 1;
        let needs = PipelineNeeds::package(&project);
        assert_eq!(
            needs.sprites,
            blend_bit(BlendMode::Alpha) | blend_bit(BlendMode::Multiply)
        );
        assert!(needs.lighting && needs.water && needs.overlays);
    }
}
