use super::GpuTexture;
use crate::UiControl;

pub(super) struct Raster {
    pub ui: UiControl,
    pub color: [f32; 4],
    pub texture: GpuTexture,
    pub size: [u32; 2],
    pub msdf: bool,
    pub minimum_height: u32,
    pub keep: bool,
}

impl Raster {
    fn matches(&self, ui: &UiControl, color: [f32; 4], size: [u32; 2]) -> bool {
        crate::ui_raster::same_control_raster(&self.ui, ui)
            && (self.msdf || self.color[..3] == color[..3])
            && if self.msdf {
                size[1] >= self.minimum_height && self.size == crate::ui_raster::distance_dimensions(size)
            } else { self.size == size }
    }
}

#[derive(Default)]
pub(super) struct ControlTextures {
    resident: Vec<Raster>,
    transient: Option<Raster>,
    selected: Option<usize>,
}

impl ControlTextures {
    pub fn select(&mut self, ui: &UiControl, color: [f32; 4], size: [u32; 2], pin: bool) -> bool {
        if let Some(index) = self
            .resident
            .iter()
            .position(|r| r.matches(ui, color, size))
        {
            self.selected = Some(index);
            self.resident[index].keep |= pin;
            return true;
        }
        if self
            .transient
            .as_ref()
            .is_some_and(|r| r.matches(ui, color, size))
        {
            self.selected = None;
            if pin {
                let raster = self.transient.take().unwrap();
                self.insert(raster, true);
            }
            return true;
        }
        false
    }

    pub fn insert(&mut self, mut raster: Raster, pin: bool) {
        if pin {
            self.selected = Some(self.resident.len());
            raster.keep = true;
            self.resident.push(raster);
        } else {
            self.selected = None;
            self.transient = Some(raster);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Return whether a reused raster already counted toward this preparation's budget.
    pub(super) fn select_for_preparation(
        &mut self,
        ui: &UiControl,
        color: [f32; 4],
        size: [u32; 2],
    ) -> Option<bool> {
        let already_budgeted = self.resident.iter().any(|raster| {
            raster.keep && raster.matches(ui, color, size)
        });
        let selected = self.selected;
        let reused = self.select(ui, color, size, true);
        self.selected = selected.or(self.selected);
        reused.then_some(already_budgeted)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn start_preparation(&mut self) {
        for raster in &mut self.resident {
            raster.keep = false;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn finish_preparation(&mut self) -> bool {
        let previous_selection = self.selected;
        let mut selection = None;
        let (mut original, mut retained) = (0, 0);
        self.resident.retain(|raster| {
            if raster.keep {
                if previous_selection == Some(original) {
                    selection = Some(retained);
                }
                retained += 1;
            }
            original += 1;
            raster.keep
        });
        self.transient = None;
        self.selected = selection.or_else(|| (retained > 0).then_some(0));
        retained > 0
    }

    fn active_raster(&self) -> &Raster {
        match self.selected {
            Some(index) => &self.resident[index],
            None => self.transient.as_ref().unwrap(),
        }
    }

    pub fn active(&self) -> &GpuTexture { &self.active_raster().texture }
    pub fn is_msdf(&self) -> bool { self.active_raster().msdf }

    pub fn msdf_bytes(&self) -> u64 {
        self.resident.iter().chain(self.transient.iter()).filter(|r| r.msdf).map(|r| r.texture.pixels * 4).sum()
    }

    pub(crate) fn is_resident(&self) -> bool {
        !self.resident.is_empty()
    }
}
