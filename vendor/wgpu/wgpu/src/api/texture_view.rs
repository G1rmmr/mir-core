use crate::*;

/// Handle to a texture view.
///
/// A `TextureView` object describes a texture and associated metadata needed by a
/// [`RenderPipeline`] or [`BindGroup`].
///
/// Corresponds to [WebGPU `GPUTextureView`](https://gpuweb.github.io/gpuweb/#gputextureview).
#[derive(Debug, Clone)]
pub struct TextureView {
    pub(crate) inner: TextureViewInner,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum TextureViewInner {
    View(dispatch::DispatchTextureView),
    #[cfg(wgpu_core)]
    Surface(dispatch::DispatchTexture),
}

impl TextureViewInner {
    #[cfg(wgpu_core)]
    pub(crate) fn as_core(&self) -> &crate::backend::wgpu_core::CoreTextureView {
        match self {
            Self::View(view) => view.as_core(),
            Self::Surface(_) => panic!("a surface attachment can only be used as a color target"),
        }
    }

    #[cfg(webgpu)]
    pub(crate) fn as_webgpu(&self) -> &crate::backend::webgpu::WebTextureView {
        match self {
            Self::View(view) => view.as_webgpu(),
            #[cfg(wgpu_core)]
            Self::Surface(_) => panic!("a native surface attachment cannot be used on WebGPU"),
        }
    }
}
#[cfg(send_sync)]
static_assertions::assert_impl_all!(TextureView: Send, Sync);

crate::cmp::impl_eq_ord_hash_proxy!(TextureView => .inner);

impl TextureView {
    /// Returns the inner hal TextureView using a callback. The hal texture will be `None` if the
    /// backend type argument does not match with this wgpu Texture
    ///
    /// # Safety
    ///
    /// - The raw handle obtained from the hal TextureView must not be manually destroyed
    #[cfg(wgpu_core)]
    pub unsafe fn as_hal<A: wgc::hal_api::HalApi, F: FnOnce(Option<&A::TextureView>) -> R, R>(
        &self,
        hal_texture_view_callback: F,
    ) -> R {
        if let TextureViewInner::View(view) = &self.inner {
            if let Some(core_view) = view.as_core_opt() {
                return unsafe {
                    core_view
                        .context
                        .texture_view_as_hal::<A, F, R>(core_view, hal_texture_view_callback)
                };
            }
        }
        hal_texture_view_callback(None)
    }
}

/// Describes a [`TextureView`].
///
/// For use with [`Texture::create_view`].
///
/// Corresponds to [WebGPU `GPUTextureViewDescriptor`](
/// https://gpuweb.github.io/gpuweb/#dictdef-gputextureviewdescriptor).
pub type TextureViewDescriptor<'a> = wgt::TextureViewDescriptor<Label<'a>>;
static_assertions::assert_impl_all!(TextureViewDescriptor<'_>: Send, Sync);
