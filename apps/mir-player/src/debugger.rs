//! Optional editor control channel for the live fixed-step simulation.
use std::{io::BufRead, sync::mpsc};

pub(super) struct Debugger {
    #[cfg(feature = "live-inspect")]
    live: Option<super::live::Live>,
    input: mpsc::Receiver<String>,
    pub(super) paused: bool,
    pub(super) steps: u32,
    tick_ms: f64,
    pub(super) tick: u64,
    last_inspection: Option<std::time::Instant>,
    breakpoint: Option<u64>,
}
impl Debugger {
    pub(super) fn connect(_root: Option<&std::path::Path>) -> Option<Self> {
        #[cfg(feature = "live-inspect")]
        if let (Some(root), Ok(mode)) = (_root, std::env::var("MIR_LIVE")) {
            let live = super::live::Live::new(root.to_owned(), mode == "control");
            live.start().ok()?;
            return Some(Self::new(mpsc::channel().1, Some(live)));
        }
        std::env::var_os("MIR_EDITOR_DEBUG_PIPE")?;
        let (tx, input) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Some(Self::new(
            input,
            #[cfg(feature = "live-inspect")]
            None,
        ))
    }
    fn new(
        input: mpsc::Receiver<String>,
        #[cfg(feature = "live-inspect")] live: Option<super::live::Live>,
    ) -> Self {
        Self {
            #[cfg(feature = "live-inspect")]
            live,
            input,
            paused: false,
            steps: 0,
            tick_ms: 0.,
            tick: 0,
            last_inspection: None,
            breakpoint: None,
        }
    }
    pub(super) fn poll(&mut self, runtime: &mir_engine::runtime::Runtime, _revision: u64) {
        #[cfg(feature = "live-inspect")]
        if let Some(mut live) = self.live.take() {
            live.poll(self, runtime, _revision);
            self.live = Some(live);
            return;
        }
        if self
            .last_inspection
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(250))
        {
            let scene = runtime.snapshot();
            let records: Vec<_> = scene
                .entities
                .iter()
                .map(|e| (e.id, &e.name, e.transform.position, &e.components))
                .collect();
            if let Ok(data) = serde_json::to_string(&records) {
                println!("MIR_ENTITIES {data}");
            }
            self.last_inspection = Some(std::time::Instant::now());
        }
        while let Ok(cmd) = self.input.try_recv() {
            match cmd.as_str() {
                "pause" => self.paused = true,
                "resume" => {
                    self.paused = false;
                    self.steps = 0
                }
                "step" if self.paused => self.steps = self.steps.saturating_add(1),
                _ => {
                    if let Some(n) = cmd
                        .strip_prefix("break ")
                        .and_then(|s| s.parse().ok())
                        .filter(|n| *n > self.tick)
                    {
                        self.breakpoint = Some(n);
                        self.paused = false;
                        self.steps = 0;
                    }
                }
            }
            self.report()
        }
    }
    pub(super) fn blocked(&self) -> bool {
        self.paused && self.steps == 0
    }
    pub(super) fn advanced(
        &mut self,
        elapsed: std::time::Duration,
        _runtime: &mir_engine::runtime::Runtime,
    ) {
        self.tick_ms = elapsed.as_secs_f64() * 1000.;
        self.tick += 1;
        self.steps = self.steps.saturating_sub(1);
        if self.breakpoint == Some(self.tick) {
            self.paused = true;
            self.breakpoint = None
        }
        #[cfg(feature = "live-inspect")]
        if let Some(live) = &mut self.live {
            if live.advanced(_runtime, self.tick) {
                self.paused = true;
                self.steps = 0;
            }
            return;
        }
        if self.paused || self.tick % 15 == 0 {
            self.report()
        }
    }
    fn report(&self) {
        println!(
            "MIR_DEBUG {} {} {:.3}",
            self.tick,
            if self.paused { "paused" } else { "running" },
            self.tick_ms
        )
    }
}

#[cfg(all(test, feature = "live-inspect"))]
mod tests {
    use super::*;
    use mir_engine::{Project, runtime::Runtime};
    use serde_json::{Value, json};
    #[test]
    fn live_reconnect_revision_removal_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = Project::new("test".into(), "starter-2d").unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let mut session = String::new();
        for control in [false, true] {
            let live = crate::live::Live::new(root.into(), control);
            live.start().unwrap();
            let old = std::mem::replace(
                &mut session,
                std::fs::read_to_string(root.join("live")).unwrap(),
            );
            let mut d = Debugger::new(mpsc::channel().1, Some(live));
            let mut query = |action: &str, rev: u64, id: &str, version: u64, entity: uuid::Uuid| {
                let req = uuid::Uuid::new_v4();
                std::fs::write(root.join(format!("request-{req}")),json!({"action":action,"revision":rev,"session":id,"version":version,"entity":entity,"event":"action_changed"}).to_string()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(35));
                d.poll(&runtime, 2);
                serde_json::from_slice::<Value>(
                    &std::fs::read(root.join(format!("reply-{req}"))).unwrap(),
                )
                .unwrap()
            };
            let id = project.scene.entities[0].id;
            assert_eq!(query("inspect", 2, &session, 1, id)["removed"], false);
            assert_eq!(
                query("inspect", 2, &session, 1, uuid::Uuid::nil())["removed"],
                true
            );
            for reply in [
                query("pause", 1, &session, 1, id),
                query("pause", 2, &old, 1, id),
                query("pause", 2, &session, 0, id),
            ] {
                assert!(reply["error"].is_string());
            }
            assert_eq!(query("pause", 2, &session, 1, id)["paused"], control);
            if control {
                assert!(query("step", 2, &session, 1, id)["error"].is_null());
                assert!(!d.blocked());
                d.advanced(std::time::Duration::ZERO, &runtime);
                assert!(d.blocked());
                assert_eq!(d.tick, 1);
                let req = uuid::Uuid::new_v4();
                let command = json!({"version":1,"session":session,"revision":2,"action":"break","event":"action_changed"});
                std::fs::write(root.join(format!("request-{req}")), command.to_string()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(35));
                d.poll(&runtime, 2);
                assert!(!d.blocked());
                runtime.step(
                    1. / 60.,
                    mir_engine::runtime::Input {
                        jump: true,
                        ..Default::default()
                    },
                );
                d.advanced(std::time::Duration::ZERO, &runtime);
                assert!(d.blocked());
            }
        }
    }
}
