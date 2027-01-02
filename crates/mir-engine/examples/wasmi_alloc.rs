//! Build for wasm32-unknown-unknown and use wasm-bindgen --target web.
//! Call the raw export returned by initSync. The high 32 bits are Rust
//! allocation requests, the low 32 bits are requested bytes, over three ticks.
fn main() {}

#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn mir_wasmi_audit(case: u32) -> u64 {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use mir_engine::{
        Entity, Project,
        runtime::{Input, Runtime},
    };

    let body = match case {
        0 | 3 => "",
        1 => "unreachable",
        2 => "i32.const 32 call $state drop",
        4 => "call $nested",
        5 => "i32.const 65536 i32.load drop",
        6 => "loop br 0 end",
        7 => "i32.const 0 i32.const 7 i64.const 0 i64.const 0 call $timer drop",
        _ => panic!("unknown callback"),
    };
    let module = format!(
        r#"(module
        (import "mir_v2" "position" (func (param i64 i64 i32) (result f32)))
        (import "mir_v1" "state" (func $state (param i32) (result f64)))
        (import "mir_v2" "timer_remaining" (func $timer (param i32 i32 i64 i64) (result i64)))
        (memory (export "memory") 1)
        (data (i32.const 0) "missing")
        (func $nested unreachable)
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) {body}))"#
    );
    let mut project = Project::new("Wasmi".into(), "empty").unwrap();
    let path = "scripts/probe.rs";
    let mut entity = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
    entity.script = Some(path.into());
    project.scene.entities.push(entity);
    project.scripts.insert(path.into(), "// probe".into());
    project.rust_modules.insert(
        path.into(),
        STANDARD.encode(wat::parse_str(module).unwrap()),
    );
    let mut live = Runtime::new(&project).unwrap();
    live.prepare_deployment().unwrap();
    assert!(live.diagnostics.is_empty());
    // Repeated traps disable the callback after three failures. Only the
    // normal path can compare the next three ticks with the same active VM.
    if case == 3 {
        for _ in 0..3 {
            live.step(1. / 60., Input::default());
        }
    }
    let sample = allocation_counter::measure(|| {
        for _ in 0..3 {
            live.step(1. / 60., Input::default());
        }
    });
    assert_eq!(
        live.diagnostics.len(),
        if matches!(case, 0 | 3) { 0 } else { 4 }
    );
    if case == 2 {
        assert!(
            live.diagnostics
                .iter()
                .any(|d| d.message.contains("Script state slots"))
        );
    }
    if case == 7 {
        assert!(live.diagnostics.iter().any(|d| d.message.contains("Unknown timer: missing")));
    }
    let calls = u32::try_from(sample.count_total).unwrap();
    let bytes = u32::try_from(sample.bytes_total).unwrap();
    (u64::from(calls) << 32) | u64::from(bytes)
}
