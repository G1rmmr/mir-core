use super::GpuTexture;
use crate::UiControl;

pub(super) struct Raster {
    pub ui: UiControl,
    pub color: [f32; 4],
    pub texture: GpuTexture,
    pub size: [u32; 2],
}

impl Raster {
    fn matches(&self, ui: &UiControl, color: [f32; 4], size: [u32; 2]) -> bool {
        crate::ui_raster::same_control_raster(&self.ui, ui)
            && self.color[..3] == color[..3]
            && self.size == size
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

    pub fn insert(&mut self, raster: Raster, pin: bool) {
        if pin {
            self.selected = Some(self.resident.len());
            self.resident.push(raster);
        } else {
            self.selected = None;
            self.transient = Some(raster);
        }
    }

    pub fn active(&self) -> &GpuTexture {
        &match self.selected {
            Some(index) => &self.resident[index],
            None => self.transient.as_ref().unwrap(),
        }
        .texture
    }

    pub(crate) fn is_resident(&self) -> bool {
        !self.resident.is_empty()
    }
}
