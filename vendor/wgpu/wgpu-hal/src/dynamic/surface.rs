use crate::{
    AcquiredImage, Api, DynDevice, DynFence, DynResource, DynSurfaceTexture, Surface,
    SurfaceConfiguration, SurfaceError,
};

use super::DynResourceExt as _;

#[derive(Debug)]
pub struct DynAcquiredSurfaceTexture {
    pub texture: Box<dyn DynSurfaceTexture>,
    /// The presentation configuration no longer matches
    /// the surface properties exactly, but can still be used to present
    /// to the surface successfully.
    pub suboptimal: bool,
}

pub trait DynSurface: DynResource {
    #[doc(hidden)]
    unsafe fn visit_images_for_views(&self, _visit: &mut dyn FnMut(u64, &dyn crate::DynTexture)) {}

    unsafe fn configure(
        &self,
        device: &dyn DynDevice,
        config: &SurfaceConfiguration,
    ) -> Result<(), SurfaceError>;

    unsafe fn unconfigure(&self, device: &dyn DynDevice);

    unsafe fn acquire_texture(
        &self,
        timeout: Option<std::time::Duration>,
        fence: &dyn DynFence,
    ) -> Result<Option<DynAcquiredSurfaceTexture>, SurfaceError>;

    unsafe fn acquire_image(
        &self,
        timeout: Option<std::time::Duration>,
        fence: &dyn DynFence,
    ) -> Result<Option<(AcquiredImage, bool)>, SurfaceError> {
        unsafe { self.acquire_texture(timeout, fence) }
            .map(|output| output.map(|a| (AcquiredImage::External(a.texture), a.suboptimal)))
    }
    unsafe fn discard_image(&self, texture: AcquiredImage) {
        unsafe { self.discard_texture(texture.into_box()) }
    }

    unsafe fn discard_texture(&self, texture: Box<dyn DynSurfaceTexture>);
}

impl<S: Surface + DynResource> DynSurface for S {
    unsafe fn visit_images_for_views(&self, visit: &mut dyn FnMut(u64, &dyn crate::DynTexture)) {
        unsafe { S::visit_images_for_views(self, &mut |key, image| visit(key, image)) }
    }

    unsafe fn configure(
        &self,
        device: &dyn DynDevice,
        config: &SurfaceConfiguration,
    ) -> Result<(), SurfaceError> {
        let device = device.expect_downcast_ref();
        #[cfg(feature = "resource-audit")]
        crate::resource_audit::record(crate::resource_audit::Request::Swapchain);
        unsafe { S::configure(self, device, config) }
    }

    unsafe fn unconfigure(&self, device: &dyn DynDevice) {
        let device = device.expect_downcast_ref();
        unsafe { S::unconfigure(self, device) }
    }

    unsafe fn acquire_texture(
        &self,
        timeout: Option<std::time::Duration>,
        fence: &dyn DynFence,
    ) -> Result<Option<DynAcquiredSurfaceTexture>, SurfaceError> {
        let fence = fence.expect_downcast_ref();
        unsafe { S::acquire_texture(self, timeout, fence) }.map(|acquired| {
            acquired.map(|ast| {
                let texture = Box::new(ast.texture);
                let suboptimal = ast.suboptimal;
                DynAcquiredSurfaceTexture {
                    texture,
                    suboptimal,
                }
            })
        })
    }

    unsafe fn acquire_image(
        &self,
        timeout: Option<std::time::Duration>,
        fence: &dyn DynFence,
    ) -> Result<Option<(AcquiredImage, bool)>, SurfaceError> {
        let fence = fence.expect_downcast_ref();
        unsafe { S::acquire_texture(self, timeout, fence) }
            .map(|output| output.map(|a| (S::A::store_surface_image(a.texture), a.suboptimal)))
    }

    unsafe fn discard_image(&self, texture: AcquiredImage) {
        unsafe { S::discard_texture(self, S::A::take_surface_image(texture)) }
    }

    unsafe fn discard_texture(&self, texture: Box<dyn DynSurfaceTexture>) {
        unsafe { S::discard_texture(self, texture.unbox()) }
    }
}
