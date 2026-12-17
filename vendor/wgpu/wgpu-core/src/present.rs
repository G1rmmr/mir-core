/*! Presentation.

## Lifecycle

Whenever a submission detects the use of any surface texture, it adds it to the device
tracker for the duration of the submission (temporarily, while recording).
It's added with `UNINITIALIZED` state and transitioned into `empty()` state.
When this texture is presented, we remove it from the device tracker as well as
extract it from the hub.
!*/

use std::{mem::ManuallyDrop, sync::Arc};

#[cfg(feature = "trace")]
use crate::device::trace::Action;
use crate::{
    conv,
    device::{Device, DeviceError, MissingDownlevelFlags, WaitIdleError},
    global::Global,
    id,
    instance::Surface,
    resource,
};

use thiserror::Error;
use wgt::SurfaceStatus as Status;

const FRAME_TIMEOUT_MS: u32 = 1000;

#[derive(Debug)]
pub(crate) struct Presentation {
    pub(crate) device: Arc<Device>,
    pub(crate) config: wgt::SurfaceConfiguration<Vec<wgt::TextureFormat>>,
    pub(crate) acquired_texture: Option<Arc<resource::Texture>>,
    texture_desc: resource::TextureDescriptor<'static>,
    format_features: wgt::TextureFormatFeatures,
    hal_usage: hal::TextureUses,
    pub(crate) clear_views: smallvec::SmallVec<[(u64, Arc<resource::SurfaceClearView>); 4]>,
    pub(crate) retired_textures: arrayvec::ArrayVec<Arc<resource::Texture>, 4>,
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum SurfaceError {
    #[error("Surface is invalid")]
    Invalid,
    #[error("Surface is not configured for presentation")]
    NotConfigured,
    #[error(transparent)]
    Device(#[from] DeviceError),
    #[error("Surface image is already acquired")]
    AlreadyAcquired,
    #[error("Texture has been destroyed")]
    TextureDestroyed,
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum ConfigureSurfaceError {
    #[error(transparent)]
    Device(#[from] DeviceError),
    #[error("Invalid surface")]
    InvalidSurface,
    #[error("The view format {0:?} is not compatible with texture format {1:?}, only changing srgb-ness is allowed.")]
    InvalidViewFormat(wgt::TextureFormat, wgt::TextureFormat),
    #[error(transparent)]
    MissingDownlevelFlags(#[from] MissingDownlevelFlags),
    #[error("`SurfaceOutput` must be dropped before a new `Surface` is made")]
    PreviousOutputExists,
    #[error("Both `Surface` width and height must be non-zero. Wait to recreate the `Surface` until the window has non-zero area.")]
    ZeroArea,
    #[error("`Surface` width and height must be within the maximum supported texture size. Requested was ({width}, {height}), maximum extent for either dimension is {max_texture_dimension_2d}.")]
    TooLarge {
        width: u32,
        height: u32,
        max_texture_dimension_2d: u32,
    },
    #[error("Surface does not support the adapter's queue family")]
    UnsupportedQueueFamily,
    #[error("Requested format {requested:?} is not in list of supported formats: {available:?}")]
    UnsupportedFormat {
        requested: wgt::TextureFormat,
        available: Vec<wgt::TextureFormat>,
    },
    #[error("Requested present mode {requested:?} is not in the list of supported present modes: {available:?}")]
    UnsupportedPresentMode {
        requested: wgt::PresentMode,
        available: Vec<wgt::PresentMode>,
    },
    #[error("Requested alpha mode {requested:?} is not in the list of supported alpha modes: {available:?}")]
    UnsupportedAlphaMode {
        requested: wgt::CompositeAlphaMode,
        available: Vec<wgt::CompositeAlphaMode>,
    },
    #[error("Requested usage {requested:?} is not in the list of supported usages: {available:?}")]
    UnsupportedUsage {
        requested: hal::TextureUses,
        available: hal::TextureUses,
    },
}

impl From<WaitIdleError> for ConfigureSurfaceError {
    fn from(e: WaitIdleError) -> Self {
        match e {
            WaitIdleError::Device(d) => ConfigureSurfaceError::Device(d),
            WaitIdleError::WrongSubmissionIndex(..) => unreachable!(),
        }
    }
}

#[derive(Debug)]
pub struct ResolvedSurfaceOutput {
    pub status: Status,
    pub texture: Option<Arc<resource::Texture>>,
}

#[repr(C)]
#[derive(Debug)]
pub struct SurfaceOutput {
    pub status: Status,
    pub texture_id: Option<id::TextureId>,
}

impl Presentation {
    pub(crate) fn new(
        device: &Arc<Device>,
        config: &wgt::SurfaceConfiguration<Vec<wgt::TextureFormat>>,
        surface: &dyn hal::DynSurface,
    ) -> Result<Self, DeviceError> {
        let texture_desc = wgt::TextureDescriptor {
            label: Some(std::borrow::Cow::Borrowed("<Surface Texture>")),
            size: wgt::Extent3d {
                width: config.width,
                height: config.height,
                depth_or_array_layers: 1,
            },
            sample_count: 1,
            mip_level_count: 1,
            format: config.format,
            dimension: wgt::TextureDimension::D2,
            usage: config.usage,
            view_formats: config.view_formats.clone(),
        };
        let format_features = wgt::TextureFormatFeatures {
            allowed_usages: wgt::TextureUsages::RENDER_ATTACHMENT,
            flags: wgt::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgt::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        };
        let hal_usage =
            conv::map_texture_usage(config.usage, config.format.into(), format_features.flags);
        let mut output = Self {
            device: device.clone(),
            config: config.clone(),
            acquired_texture: None,
            texture_desc,
            format_features,
            hal_usage,
            retired_textures: Default::default(),
            clear_views: Default::default(),
        };
        for _ in 0..(config.desired_maximum_frame_latency.saturating_add(1) as usize).clamp(2, 4) {
            output
                .retired_textures
                .push(Arc::new(output.vacant_texture()));
        }
        let mut result = Ok(());
        // Views may be created while configuring the swapchain. Rendering
        // still waits for the normal acquire and submission synchronization.
        unsafe {
            surface.visit_images_for_views(&mut |key, image| {
                if result.is_ok() {
                    result = Self::clear_view(device, config.format, image)
                        .map(|view| output.clear_views.push((key, view)));
                }
            })
        };
        result.map(|()| output)
    }

    fn cached_surface_attachment(
        &mut self,
        image: &hal::AcquiredImage,
    ) -> Result<Arc<resource::SurfaceClearView>, DeviceError> {
        let key = image.swapchain_image_key();
        if let Some(view) =
            key.and_then(|key| self.clear_views.iter().find(|(stored, _)| *stored == key))
        {
            return Ok(view.1.clone());
        }
        let view = Self::clear_view(&self.device, self.config.format, image.as_ref().borrow())?;
        if let Some(key) = key {
            self.clear_views.push((key, view.clone()));
        }
        Ok(view)
    }

    fn vacant_texture(&self) -> resource::Texture {
        resource::Texture::new(
            &self.device,
            None,
            self.hal_usage,
            &self.texture_desc,
            self.format_features,
            resource::TextureClearMode::None,
            true,
        )
    }

    fn clear_view(
        device: &Arc<Device>,
        format: wgt::TextureFormat,
        image: &dyn hal::DynTexture,
    ) -> Result<Arc<resource::SurfaceClearView>, DeviceError> {
        let descriptor = hal::TextureViewDescriptor {
            label: crate::hal_label(
                Some("(wgpu internal) clear surface texture view"),
                device.instance_flags,
            ),
            format,
            dimension: wgt::TextureViewDimension::D2,
            usage: hal::TextureUses::COLOR_TARGET,
            range: wgt::ImageSubresourceRange::default(),
        };
        let raw = unsafe { device.raw().create_texture_view(image, &descriptor) }
            .map_err(|e| device.handle_hal_error(e))?;
        Ok(Arc::new(resource::SurfaceClearView {
            raw: ManuallyDrop::new(raw),
            device: device.clone(),
        }))
    }
}

impl Surface {
    pub fn get_current_texture(&self) -> Result<ResolvedSurfaceOutput, SurfaceError> {
        profiling::scope!("Surface::get_current_texture");

        let mut presentation = self.presentation.lock();
        let present = presentation.as_mut().ok_or(SurfaceError::NotConfigured)?;
        present.device.check_is_valid()?;
        if present.acquired_texture.is_some() {
            return Err(SurfaceError::AlreadyAcquired);
        }
        let device = present.device.clone();
        let fence = device.fence.read();

        let suf = self.raw(device.backend()).unwrap();
        let (texture, status) = match unsafe {
            suf.acquire_image(
                Some(std::time::Duration::from_millis(FRAME_TIMEOUT_MS as u64)),
                fence.as_ref(),
            )
        } {
            Ok(Some((image, suboptimal))) => {
                drop(fence);

                let clear_view = match &image {
                    #[cfg(metal)]
                    hal::AcquiredImage::Metal(drawable) => {
                        resource::SurfaceAttachment::Drawable(drawable.color_attachment())
                    }
                    _ => match present.cached_surface_attachment(&image) {
                        Ok(view) => resource::SurfaceAttachment::Cached(view),
                        Err(error) => {
                            unsafe { suf.discard_image(image) };
                            return Err(error.into());
                        }
                    },
                };
                let retired = {
                    let mut trackers = device.trackers.lock();
                    present
                        .retired_textures
                        .iter_mut()
                        .position(|slot| trackers.textures.release_retired_surface(slot))
                };
                let texture = match retired {
                    Some(index) => {
                        let slot = &mut present.retired_textures[index];
                        Arc::get_mut(slot)
                            .expect("retired surface has a unique owner")
                            .acquire_surface(image, clear_view);
                        Arc::clone(slot)
                    }
                    None => {
                        let mut fresh = present.vacant_texture();
                        fresh.acquire_surface(image, clear_view);
                        let fresh = Arc::new(fresh);
                        if !present.retired_textures.is_full() {
                            present.retired_textures.push(fresh.clone());
                        }
                        fresh
                    }
                };
                device
                    .trackers
                    .lock()
                    .textures
                    .insert_single(&texture, hal::TextureUses::UNINITIALIZED);

                present.acquired_texture = Some(texture.clone());

                let status = if suboptimal {
                    Status::Suboptimal
                } else {
                    Status::Good
                };
                (Some(texture), status)
            }
            Ok(None) => (None, Status::Timeout),
            Err(err) => (
                None,
                match err {
                    hal::SurfaceError::Lost => Status::Lost,
                    hal::SurfaceError::Device(err) => {
                        return Err(device.handle_hal_error(err).into());
                    }
                    hal::SurfaceError::Outdated => Status::Outdated,
                    hal::SurfaceError::Other(msg) => {
                        log::error!("acquire error: {}", msg);
                        Status::Lost
                    }
                },
            ),
        };

        Ok(ResolvedSurfaceOutput { status, texture })
    }

    pub fn present(&self) -> Result<Status, SurfaceError> {
        profiling::scope!("Surface::present");

        let mut presentation = self.presentation.lock();
        let present = match presentation.as_mut() {
            Some(present) => present,
            None => return Err(SurfaceError::NotConfigured),
        };

        let device = &present.device;

        let texture = present
            .acquired_texture
            .take()
            .ok_or(SurfaceError::AlreadyAcquired)?;

        let result = match texture.inner.snatch(&mut device.snatchable_lock.write()) {
            None => return Err(SurfaceError::TextureDestroyed),
            Some(resource::TextureInner::Surface { raw }) => {
                let raw_surface = self.raw(device.backend()).unwrap();
                // try_present consumes the frame even when the device has been
                // destroyed. Release the image before swapchain teardown.
                if let Err(error) = device.check_is_valid() {
                    unsafe { raw_surface.discard_image(raw) };
                    return Err(error.into());
                }
                let queue = device.get_queue().unwrap();
                let raw_queue = queue.raw();
                unsafe { raw_queue.present_image(raw_surface, raw) }
            }
            _ => unreachable!(),
        };

        match result {
            Ok(()) => Ok(Status::Good),
            Err(err) => match err {
                hal::SurfaceError::Lost => Ok(Status::Lost),
                hal::SurfaceError::Device(err) => {
                    Err(SurfaceError::from(device.handle_hal_error(err)))
                }
                hal::SurfaceError::Outdated => Ok(Status::Outdated),
                hal::SurfaceError::Other(msg) => {
                    log::error!("acquire error: {}", msg);
                    Err(SurfaceError::Invalid)
                }
            },
        }
    }

    pub fn discard(&self) -> Result<(), SurfaceError> {
        profiling::scope!("Surface::discard");

        let mut presentation = self.presentation.lock();
        let present = match presentation.as_mut() {
            Some(present) => present,
            None => return Err(SurfaceError::NotConfigured),
        };

        let device = &present.device;

        // Discard also runs from Drop after device loss. It submits no work.
        let texture = present
            .acquired_texture
            .take()
            .ok_or(SurfaceError::AlreadyAcquired)?;

        match texture.inner.snatch(&mut device.snatchable_lock.write()) {
            None => return Err(SurfaceError::TextureDestroyed),
            Some(resource::TextureInner::Surface { raw }) => {
                let raw_surface = self.raw(device.backend()).unwrap();
                unsafe { raw_surface.discard_image(raw) };
            }
            _ => unreachable!(),
        }

        Ok(())
    }
}

impl Global {
    pub fn surface_get_current_texture(
        &self,
        surface_id: id::SurfaceId,
        texture_id_in: Option<id::TextureId>,
    ) -> Result<SurfaceOutput, SurfaceError> {
        let surface = self.surfaces.get(surface_id);

        let fid = self.hub.textures.prepare(texture_id_in);

        #[cfg(feature = "trace")]
        if let Some(present) = surface.presentation.lock().as_ref() {
            if let Some(ref mut trace) = *present.device.trace.lock() {
                trace.add(Action::GetSurfaceTexture {
                    id: fid.id(),
                    parent_id: surface_id,
                });
            }
        }

        let ResolvedSurfaceOutput { status, texture } = match surface.get_current_texture() {
            Ok(output) => output,
            Err(error) => {
                fid.cancel();
                return Err(error);
            }
        };
        let texture_id = match texture {
            Some(texture) => Some(fid.assign(resource::Fallible::Valid(texture))),
            None => {
                fid.cancel();
                None
            }
        };

        Ok(SurfaceOutput { status, texture_id })
    }

    pub fn surface_present(&self, surface_id: id::SurfaceId) -> Result<Status, SurfaceError> {
        let surface = self.surfaces.get(surface_id);

        #[cfg(feature = "trace")]
        if let Some(present) = surface.presentation.lock().as_ref() {
            if let Some(ref mut trace) = *present.device.trace.lock() {
                trace.add(Action::Present(surface_id));
            }
        }

        surface.present()
    }

    pub fn surface_texture_discard(&self, surface_id: id::SurfaceId) -> Result<(), SurfaceError> {
        let surface = self.surfaces.get(surface_id);

        #[cfg(feature = "trace")]
        if let Some(present) = surface.presentation.lock().as_ref() {
            if let Some(ref mut trace) = *present.device.trace.lock() {
                trace.add(Action::DiscardSurfaceTexture(surface_id));
            }
        }

        surface.discard()
    }
}
