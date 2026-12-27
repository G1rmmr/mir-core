//! Offscreen comparison only. No renderer startup, package or replay changes.
#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
mod geometry;
#[cfg(not(target_arch = "wasm32"))]
mod native;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    native::run();
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[test]
fn valid_shader() {
    let module = naga::front::wgsl::parse_str(include_str!("path.wgsl")).unwrap();
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap();
}
