//! A dedicated process keeps unrelated Wasm and HAL work out of the deltas.
#![cfg(feature = "allocation-audit")]

use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_engine::{
    Entity, Project,
    render::allocation_probe::Probe,
    runtime::{Input, Runtime},
    wasm_allocation_audit::Counts,
};

fn measure(hook: bool, export: bool, body: &str) -> Counts {
    let allocator = if hook {
        r#"(import "mir_audit_v1" "heap_request" (func $report (param i32)))
           (global $next (mut i32) (i32.const 32))
           (func $allocate (param $n i32) (result i32)
              (call $report (local.get $n))
              (global.get $next)
              (global.set $next (i32.add (global.get $next) (local.get $n))))"#
    } else {
        ""
    };
    let export = if export { r#"(export "memory")"# } else { "" };
    let wasm = wat::parse_str(format!(
        r#"(module {allocator}
        (memory {export} 1 2)
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) {body}))"#
    ))
    .unwrap();
    let mut project = Project::new("Audit".into(), "empty").unwrap();
    let path = "scripts/probe.rs";
    project.scripts.insert(path.into(), "// Probe".into());
    project
        .rust_modules
        .insert(path.into(), STANDARD.encode(wasm));
    let mut actor = Entity::sprite("Probe", [0.; 3], [1.; 3], [1.; 4]);
    actor.script = Some(path.into());
    project.scene.entities.push(actor);
    let mut runtime = Runtime::new(&project).unwrap();
    let baseline = Counts::snapshot();
    runtime.step(1. / 60., Input::default());
    let counts = baseline.elapsed();
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    counts
}

#[test]
fn wasm_allocator_controls() {
    let clean = Counts {
        callbacks: 1,
        ..Default::default()
    };
    assert_eq!(measure(true, true, ""), clean);
    assert_eq!(Counts::default().verify(), Ok(()));
    assert_eq!(clean.verify(), Ok(()));

    let heap = measure(
        true,
        true,
        "(i32.store (call $allocate (i32.const 37)) (i32.const 7))",
    );
    assert_eq!(
        heap,
        Counts {
            heap_requests: 1,
            heap_bytes: 37,
            ..clean
        }
    );
    let detected = Err("Post-load Wasm heap request or linear memory growth detected");
    assert_eq!(heap.verify(), detected);

    let growth = measure(true, true, "(drop (memory.grow (i32.const 1)))");
    assert_eq!(
        growth,
        Counts {
            growth_bytes: 65536,
            ..clean
        }
    );
    assert_eq!(growth.verify(), detected);

    // Rejected growth does not change the actual size.
    assert_eq!(
        measure(true, true, "(drop (memory.grow (i32.const 2)))"),
        clean
    );
    let incomplete = Err("Incomplete Wasm allocation audit: missing heap hook or memory export");
    assert_eq!(measure(false, true, "").verify(), incomplete);
    assert_eq!(measure(true, false, "").verify(), incomplete);
    let opaque = measure(false, false, "(drop (memory.grow (i32.const 1)))");
    assert_eq!(
        opaque,
        Counts {
            unhooked_callbacks: 1,
            no_memory_export: 1,
            ..clean
        }
    );
    assert_eq!(opaque.verify(), incomplete);
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn gpu_allocator_controls() {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all().with_env(),
        ..Default::default()
    });
    let adapter =
        pollster::block_on(instance.request_adapter(&Default::default())).expect("GPU adapter");
    let info = adapter.get_info();
    println!(
        "backend={:?} type={:?} name={}",
        info.backend, info.device_type, info.name
    );
    let (device, _queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None))
            .unwrap();
    let mut probe = Probe::default();
    probe.enable(|| None);
    assert!(probe.gpu_requests().all(|(_, _, count)| count == 0));
    let _buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("allocation audit positive control"),
        size: 256,
        usage: wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let (_, _, buffers) = probe
        .gpu_requests()
        .find(|(name, _, _)| *name == "buffers")
        .unwrap();
    assert_eq!(buffers, 1);
}
