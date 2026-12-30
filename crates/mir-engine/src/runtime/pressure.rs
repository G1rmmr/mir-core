//! Bounded, observational diagnostics. Never serialized into gameplay or replay state.
use super::{Diagnostic, DiagnosticSeverity, Runtime};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
pub struct PoolPressure {
    pub prefab: Uuid,
    pub reserved: usize,
    pub active: usize,
    pub returning: usize,
    pub peak: usize,
    pub rejections: u64,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
pub struct CapacityFault {
    pub tick: u64,
    pub reason_id: &'static str,
    pub pool: Option<PoolPressure>,
    pub dropped: u64,
}

pub(super) struct Pressure {
    faults: Vec<CapacityFault>,
    missed: u64,
    notices: Vec<Diagnostic>,
}

impl Default for Pressure {
    fn default() -> Self {
        let mut notices = Vec::with_capacity(4);
        for _ in 0..2 {
            for (file, message) in [
                (
                    "gameplay events",
                    "Gameplay event buffer full. Excess events were dropped.",
                ),
                (
                    "user events",
                    "User event buffer full. Excess events were dropped.",
                ),
            ] {
                notices.push(Diagnostic {
                    severity: DiagnosticSeverity::Notice,
                    entity: None,
                    file: file.into(),
                    message: message.into(),
                });
            }
        }
        Self {
            faults: Vec::with_capacity(32),
            missed: 0,
            notices,
        }
    }
}

impl Pressure {
    pub(super) fn reset(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        self.faults.clear();
        self.missed = 0;
        for diagnostic in diagnostics.drain(..) {
            if self.notices.len() < self.notices.capacity()
                && diagnostic.severity == DiagnosticSeverity::Notice
                && matches!(diagnostic.file.as_str(), "gameplay events" | "user events")
            {
                self.notices.push(diagnostic);
            }
        }
    }
    pub(super) fn record(&mut self, fault: CapacityFault) {
        if self.faults.len() == self.faults.capacity() {
            self.missed = self.missed.saturating_add(1);
        } else {
            self.faults.push(fault);
        }
    }
}

impl Runtime {
    /// First capacity failures in this world and number of records omitted after saturation.
    pub fn capacity_faults(&self) -> (&[CapacityFault], u64) {
        (&self.pressure.faults, self.pressure.missed)
    }
    pub(super) fn overflow_notice(&mut self, user: bool, dropped: u64) {
        let (reason_id, file) = if user {
            ("user_event_overflow", "user events")
        } else {
            ("gameplay_event_overflow", "gameplay events")
        };
        self.pressure.record(CapacityFault {
            tick: self.telemetry.tick,
            reason_id,
            pool: None,
            dropped,
        });
        if self.diagnostics.len() < self.diagnostics.capacity()
            && let Some(index) = self.pressure.notices.iter().position(|d| d.file == file)
        {
            self.diagnostics
                .push(self.pressure.notices.swap_remove(index));
        }
    }
}
