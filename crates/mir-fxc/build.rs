fn main() {
    println!("cargo:rustc-check-cfg=cfg(mir_fxc_baked)");
    #[cfg(all(windows, feature = "vendored"))]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("PROFILE").as_deref() == Ok("release")
    {
        bake::run();
        println!("cargo:rustc-cfg=mir_fxc_baked");
    }
}

#[cfg(all(windows, feature = "vendored"))]
#[path = "../mir-engine/src/render/primitive_shader.rs"]
#[allow(dead_code)]
mod primitive_shader;

#[cfg(all(windows, feature = "vendored"))]
mod bake;
