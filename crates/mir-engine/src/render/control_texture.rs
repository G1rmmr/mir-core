use super::GpuTexture;
use crate::UiControl;

pub(super) struct Raster {
    pub ui: UiControl,
    pub color: [f32; 4],
    pub texture: GpuTexture,
    pub size: [u32; 2],
    pub msdf: bool,
    pub minimum_height: u32,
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
