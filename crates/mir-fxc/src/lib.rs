//! Install only bytecode emitted by our build script. No asset or project input
//! is allowed to provide a shader binary.
#![cfg(all(windows, feature = "vendored"))]

/// Subsequent renderers in the same process reuse the same immutable table.
pub fn install() {
    #[cfg(mir_fxc_baked)]
    {
        // SAFETY: build.rs compiled each entry with FXC from the exact hashed
        // HLSL, stage, entry point, source name and strict release flags.
        unsafe {
            wgpu_hal::dx12::install_fxc_shaders(include!(concat!(env!("OUT_DIR"), "/fxc.rs")))
        }
    }
}
