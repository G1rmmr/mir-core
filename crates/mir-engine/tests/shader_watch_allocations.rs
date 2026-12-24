#![cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]

use mir_engine::{
    Entity, Project,
    material::{MaterialProgram, PostEffect},
    render::{Renderer, shader_reload::ShaderWatch},
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

struct Count;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicUsize = AtomicUsize::new(0);

fn record() {
    if ACTIVE.load(Relaxed) {
        CALLS.fetch_add(1, Relaxed);
    }
}

unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        record();
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOC: Count = Count;

struct Cleanup(std::path::PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A dedicated test process with real GPU initialization; kept ignored on
/// headless CI. Run on each native backend with --ignored --nocapture.
#[test]
#[ignore = "requires native GPU adapter; measures steady-state Rust heap calls"]
fn unchanged_wgsl_workspace_has_no_runtime_allocations() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let dir = std::env::temp_dir().join(format!(
        "mir-wgsl-idle-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    fs::create_dir(&dir)?;
    let _cleanup = Cleanup(dir.clone());
    let mut project = Project::new("Allocation probe".into(), "empty")?;
    let mut sprite = Entity::sprite("Color patch", [0.; 3], [2., 2., 1.], [1.; 4]);
    sprite.visual.as_mut().unwrap().material_program = Some(MaterialProgram::Wgsl {
        source: "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> { return rgb; }"
            .into(),
    });
    project.scene.entities.push(sprite);
    #[cfg(feature = "post-fx")]
    {
        project.scene.post_process = vec![PostEffect::Wgsl {
            source: "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return rgba; }"
                .into(),
        }];
    }
    let mut renderer = pollster::block_on(Renderer::offscreen(256, 144))?;
    let mut watch = ShaderWatch::open(&dir, &project)?;
    println!(
        "Adapter: {} {:?}; {} watched files",
        renderer.adapter_name,
        renderer.adapter_backend,
        watch.files().count()
    );
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(132));
        assert!(!watch.poll(&mut renderer, |_| panic!("unexpected idle event")));
    }
    CALLS.store(0, Relaxed);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(132));
        ACTIVE.store(true, Relaxed);
        let changed = watch.poll(&mut renderer, |_| panic!("unexpected idle event"));
        ACTIVE.store(false, Relaxed);
        assert!(!changed);
    }
    let calls = CALLS.load(Relaxed);
    println!("20 unchanged scans, {calls} Rust heap allocations");
    assert_eq!(calls, 0);
    Ok(())
}
