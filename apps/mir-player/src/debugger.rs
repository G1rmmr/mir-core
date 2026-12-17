//! Optional editor control channel for the live fixed-step simulation.
use std::{io::BufRead, sync::mpsc};

pub(super) struct Debugger {
    input: mpsc::Receiver<String>,
    paused: bool,
    steps: u32,
    tick_ms: f64,
    tick: u64,
    last_inspection: Option<std::time::Instant>,
    breakpoint: Option<u64>,
}
impl Debugger {
    pub(super) fn connect() -> Option<Self> {
        std::env::var_os("MIR_EDITOR_DEBUG_PIPE")?;
        let (tx, input) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Some(Self {
            input,
            paused: false,
            steps: 0,
            tick_ms: 0.,
            tick: 0,
            last_inspection: None,
            breakpoint: None,
        })
    }
    pub(super) fn poll(&mut self, runtime: &mir_engine::runtime::Runtime) {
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
    pub(super) fn advanced(&mut self, elapsed: std::time::Duration) {
        self.tick_ms = elapsed.as_secs_f64() * 1000.;
        self.tick += 1;
        self.steps = self.steps.saturating_sub(1);
        if self.breakpoint == Some(self.tick) {
            self.paused = true;
            self.breakpoint = None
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
