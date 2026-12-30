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
