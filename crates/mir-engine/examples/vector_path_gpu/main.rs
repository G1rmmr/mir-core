//! Offscreen comparison only. No renderer startup, package or replay changes.
#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
use mir_engine::vector_path::geometry;
#[cfg(not(target_arch = "wasm32"))]
mod native;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    native::run();
}

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(any(test, not(target_arch = "wasm32")))]
const SHADER: &str = concat!(
    include_str!("../../src/vector_path/crossing.wgsl"),
    include_str!("path.wgsl")
);

#[test]
fn valid_shader() {
    let module = naga::front::wgsl::parse_str(SHADER).unwrap();
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap();
}
