use super::{Scope, Stage, finish_after_shutdown, start, thread_sample, totals};
use std::{hint::black_box, process::Command, sync::Barrier, thread};

fn inject() {
    drop(black_box(Box::new([7_u8; 37])));
}

// Each invocation needs fresh global counters and no other test threads.
#[test]
fn allocator_controls() {
    const CHILD: &str = "MIR_PLAYER_ALLOCATOR_CONTROL";
    if let Ok(case) = std::env::var(CHILD) {
        run_control(&case);
        return;
    }

    for (case, bucket) in [
        ("clean", "other"),
        ("tick", "tick"),
        ("transition", "transition"),
        ("restart", "restart"),
        ("presentation", "presentation"),
        ("render", "render"),
        ("audio", "audio"),
        ("save", "save"),
        ("restore", "restore"),
        ("between", "other"),
        ("worker", "other"),
        ("error", "tick"),
        ("first-cache-miss", "render"),
        ("shutdown-wait", "render"),
        ("late-prefetch", "other"),
        ("late-audio", "other"),
        ("shutdown-error", "other"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                thread::current().name().unwrap(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, case)
            .env_remove("MIR_ALLOCATION_STACKS")
            .env_remove("MIR_UNIX_ALLOCATION_STACKS")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let samples = usize::from(bucket != "other") + usize::from(case == "shutdown-wait");
        let counts = if matches!(case, "clean" | "shutdown-error") {
            "calls=0 bytes=0"
        } else {
            "calls=1 bytes=37"
        };
        let expected = format!("MIR allocation audit {bucket} samples={samples} {counts}");
        assert!(
            output.status.success() && stdout.lines().any(|line| line == expected),
            "{case}: expected {expected}, got {output:?}"
        );
    }
}

fn run_control(case: &str) {
    let sync = Barrier::new(2);
    thread::scope(|threads| {
        threads.spawn(|| {
            sync.wait();
            sync.wait();
            if matches!(case, "worker" | "late-prefetch" | "late-audio") {
                inject();
            }
            sync.wait();
            sync.wait();
        });
        sync.wait();
        inject(); // Before initial loading completes.
        start();
        let release = || {
            sync.wait();
            sync.wait();
        };
        let local;
        {
            let tick = Scope::enter(Stage::Tick);
            if !matches!(case, "late-prefetch" | "late-audio") {
                release();
            }
            local = thread_sample();
            match case {
                "tick" => inject(),
                "error" => {
                    let error = String::from("0123456789012345678901234567890123456");
                    drop(black_box(Err::<(), _>(error)));
                }
                "transition" | "restart" => {
                    inject();
                    tick.classify(if case == "restart" {
                        Stage::Restart
                    } else {
                        Stage::Transition
                    });
                }
                _ => {}
            }
        }
        if case == "between" {
            inject();
            drop(Scope::enter(Stage::Tick));
        }
        for (name, stage) in [
            ("presentation", Stage::Presentation),
            ("render", Stage::Render),
            ("audio", Stage::Audio),
            ("save", Stage::Save),
            ("restore", Stage::Restore),
        ] {
            let _scope = Scope::enter(stage);
            if case == name {
                inject();
            }
            if case == "first-cache-miss" && name == "render" {
                let mut cache = None;
                for _ in 0..2 {
                    black_box(cache.get_or_insert_with(|| Box::new([7_u8; 37])));
                }
            }
        }
        if case == "shutdown-wait" {
            let _wait = Scope::enter(Stage::Render);
            inject();
        }
        let mut audio_stopped = false;
        let result = finish_after_shutdown(
            || {
                if case == "late-prefetch" {
                    release();
                }
                if case == "shutdown-error" {
                    return Err("worker failed");
                }
                Ok(())
            },
            || {
                if case == "late-audio" {
                    release();
                }
                audio_stopped = true;
                Ok(())
            },
        );
        assert!(audio_stopped);
        sync.wait();
        inject(); // After the measurement fence.
        assert_eq!(local, Some((0, 0)));
        if case == "shutdown-error" {
            assert_eq!(result, Err("worker failed"));
            assert_eq!(totals(), (0, 0));
        } else if case == "clean" {
            assert_eq!(result, Ok(()));
            assert_eq!(totals(), (0, 0));
        } else {
            assert_eq!(result, Err("Post-load Rust allocator requests detected"));
            assert_eq!(totals(), (1, 37));
        }
    });
}

// Keep the normal and trapped callback in separate processes. #76 also uses
// this harness with MIR_VM_AUDIT_CASE=nested, oob, or fuel to reproduce
// engine-generated traps without excluding the provider from measurement.
#[test]
fn allocator_controls_vm_callbacks() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use mir_engine::{Entity, Project, runtime::{Input, Runtime}};

    const CASE: &str = "MIR_VM_AUDIT_CASE";
    let Ok(case) = std::env::var(CASE) else {
        for case in ["normal", "trap", "nested", "oob", "fuel", "timer"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread::current().name().unwrap(), "--nocapture", "--test-threads=1"])
                .env(CASE, case)
                .output().unwrap();
            assert!(output.status.success() && String::from_utf8_lossy(&output.stdout)
                .lines().any(|s| s == "MIR allocation audit tick samples=3 calls=0 bytes=0"),
                "{case}: {output:?}");
        }
        return;
    };
    let body = match case.as_str() {
        "normal" => "",
        "trap" => "unreachable",
        "nested" => "call $helper",
        "oob" => "i32.const 65536 i32.load drop",
        "fuel" => "loop br 0 end",
        // Explicit probe for a host error, separate from guest trap controls.
        "host" => "i32.const 32 call $state drop",
        "timer" => "i32.const 0 i32.const 7 i64.const 0 i64.const 0 call $timer drop",
        _ => panic!("unknown VM audit case"),
    };
    let host = if case == "host" {
        r#"(import "mir_v1" "state" (func $state (param i32) (result f64)))"#
    } else if case == "timer" {
        r#"(import "mir_v2" "timer_remaining" (func $timer (param i32 i32 i64 i64) (result i64)))"#
    } else {
        ""
    };
    let wasm = format!(r#"(module
        {host}
        (import "mir_v2" "position" (func (param i64 i64 i32) (result f32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "missing")
        (func $helper unreachable)
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) {body}))"#);
    let mut project = Project::new("VM audit".into(), "empty").unwrap();
    let path = "scripts/probe.rs";
    let mut entity = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
    entity.script = Some(path.into());
    project.scene.entities.push(entity);
    project.scripts.insert(path.into(), "// probe".into());
    project.rust_modules.insert(path.into(), STANDARD.encode(wat::parse_str(wasm).unwrap()));
    let mut live = Runtime::new(&project).unwrap();
    live.prepare_deployment().unwrap();
    assert!(live.diagnostics.is_empty());

    start();
    for _ in 0..3 {
        let _scope = Scope::enter(Stage::Tick);
        live.step(1. / 60., Input::default());
    }
    let result = super::finish();
    assert_eq!(live.diagnostics.len(), if case == "normal" { 0 } else { 4 });
    if case == "timer" {
        assert!(live.diagnostics.iter().any(|d| d.message.contains("Unknown timer: missing")));
    }
    if case == "host" {
        assert!(live.diagnostics.iter().any(|d| d.message.contains("Script state slots")));
    }
    result.unwrap();
}
