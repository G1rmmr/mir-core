//! Bounded, observational diagnostics. Never serialized into gameplay or replay state.
use super::{Diagnostic, DiagnosticSeverity, Runtime};
use serde::Serialize;
use uuid::Uuid;

/// Snapshot of a prefab pool when a request is refused.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
pub struct PoolPressure {
    /// Prefab whose pool received the request.
    pub prefab: Uuid,
    /// Number of slots reserved in the pool.
    pub reserved: usize,
    /// Instances currently in use.
    pub active: usize,
    /// Instances awaiting release before their slots can be reused.
    pub returning: usize,
    /// Highest observed occupancy of this pool.
    pub peak: usize,
    /// Cumulative requests refused by this pool.
    pub rejections: u64,
}

/// A bounded diagnostic captured without formatting a runtime message.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
pub struct CapacityFault {
    /// Simulation tick that observed the fault.
    pub tick: u64,
    /// Stable identifier used to look up the diagnostic outside the simulation.
    pub reason_id: &'static str,
    /// Occupancy data when the fault concerns a prefab pool.
    pub pool: Option<PoolPressure>,
    /// Number of dropped items associated with this fault.
    pub dropped: u64,
}

// A link can deliver one of each report before the new scene reports its own.
const WORLD_FILES: [&str; 4] = ["time", "set_parent", "scene graph", "physics"];
const WORLD_MESSAGE_BYTES: usize = 192;
pub(super) const REPORT_SLOTS: usize = 4 + 2 * WORLD_FILES.len();

pub(super) struct Pressure {
    faults: Vec<CapacityFault>,
    missed: u64,
    notices: Vec<Diagnostic>,
    script_reports: Vec<Diagnostic>,
    link_script_reports: Vec<Diagnostic>,
}

impl Default for Pressure {
    fn default() -> Self {
        let mut notices = Vec::with_capacity(REPORT_SLOTS);
        for _ in 0..2 {
            for file in WORLD_FILES {
                notices.push(Diagnostic {
                    severity: if file == "scene graph" {
                        DiagnosticSeverity::Error
                    } else {
                        DiagnosticSeverity::Notice
                    },
                    entity: None,
                    file: file.into(),
                    message: String::with_capacity(WORLD_MESSAGE_BYTES),
                });
            }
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
            script_reports: Vec::new(),
            link_script_reports: Vec::new(),
        }
    }
}

// Formatting a diagnostic must never grow the pre-sized strings.
struct FixedText<'a>(&'a mut String);

impl std::fmt::Write for FixedText<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if text.len() > self.0.capacity() - self.0.len() {
            return Err(std::fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

const PATH_BYTES: usize = 256;
const MESSAGE_BYTES: usize = 768;
pub(super) const SCRIPT_REPORT_SLOTS: usize = crate::MAX_CONSECUTIVE_TRAPS as usize + 1;

fn script_row() -> Diagnostic {
    Diagnostic {
        severity: DiagnosticSeverity::Error,
        entity: None,
        file: String::with_capacity(PATH_BYTES),
        message: String::with_capacity(MESSAGE_BYTES),
    }
}

// A stop pass can fail once per callback. Only one world stops at a time,
// so the session lends these rows to the entered world until its next exit.
#[derive(Default)]
pub(super) struct StopReports {
    rows: Vec<Diagnostic>,
    used: usize,
    delivered: std::ops::Range<usize>,
    dropped: u64,
}

impl StopReports {
    pub(super) fn prepare(&mut self, count: usize) {
        self.rows.resize_with(count.saturating_sub(self.delivered.len()), script_row);
    }

    pub(super) fn reclaim(&mut self, diagnostics: &mut Vec<Diagnostic>, tick_start: &mut usize) {
        let range = std::mem::take(&mut self.delivered);
        if !range.is_empty() && range.end <= diagnostics.len() {
            // Previous stop reports precede the current tick's link diagnostics.
            *tick_start -= (*tick_start).min(range.end).saturating_sub(range.start);
            self.rows.extend(diagnostics.drain(range));
        }
    }

    pub(super) fn report(
        &mut self,
        entity: Option<Uuid>,
        file: &str,
        message: std::fmt::Arguments<'_>,
    ) {
        if let Some(row) = self.rows.get_mut(self.used)
            && fill_script_row(row, entity, file, message)
        {
            self.used += 1;
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }
}

fn fill_script_row(
    row: &mut Diagnostic,
    entity: Option<Uuid>,
    file: &str,
    message: std::fmt::Arguments<'_>,
) -> bool {
    row.entity = entity;
    row.file.clear();
    row.message.clear();
    if file.len() > row.file.capacity()
        || std::fmt::write(&mut FixedText(&mut row.message), message).is_err()
    {
        return false;
    }
    row.file.push_str(file);
    true
}

impl Runtime {
    pub(super) fn deliver_stop_reports(&mut self) {
        let reports = &mut self.session.stop_reports;
        let start = self.diagnostics.len();
        self.diagnostics.extend(reports.rows.drain(..reports.used));
        reports.delivered = start..self.diagnostics.len();
        reports.used = 0;
        if reports.dropped != 0 {
            self.pressure.record(CapacityFault {
                tick: self.telemetry.tick,
                reason_id: "script_diagnostic_overflow",
                pool: None,
                dropped: std::mem::take(&mut reports.dropped),
            });
        }
    }
}

impl Pressure {
    pub(super) fn prepare_scripts(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        // A full run of reports plus its disabling notice. A single bounded
        // world pool also covers scripts repeatedly attached to recycled rows.
        diagnostics.reserve_exact(SCRIPT_REPORT_SLOTS + REPORT_SLOTS);
        self.script_reports.reserve_exact(SCRIPT_REPORT_SLOTS);
        self.script_reports.resize_with(SCRIPT_REPORT_SLOTS, script_row);
    }

    pub(super) fn prepare_link_scripts(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        // Keep the world budget available even when a link brings a full
        // tick of diagnostics from its source.
        let total = REPORT_SLOTS + self.script_reports.capacity() + SCRIPT_REPORT_SLOTS;
        diagnostics.reserve_exact(total.saturating_sub(diagnostics.len()));
        self.link_script_reports
            .reserve_exact(SCRIPT_REPORT_SLOTS.saturating_sub(self.link_script_reports.len()));
        self.link_script_reports.resize_with(SCRIPT_REPORT_SLOTS, script_row);
    }

    pub(super) fn script_error(
        &mut self,
        diagnostics: &mut Vec<Diagnostic>,
        tick: u64,
        entity: Option<Uuid>,
        file: &str,
        message: std::fmt::Arguments<'_>,
    ) {
        if diagnostics.len() < diagnostics.capacity()
            && let Some(mut row) = self.script_reports.pop()
        {
            if fill_script_row(&mut row, entity, file, message) {
                diagnostics.push(row);
                return;
            }
            self.script_reports.push(row);
        }
        self.record(CapacityFault {
            tick,
            reason_id: "script_diagnostic_overflow",
            pool: None,
            dropped: 1,
        });
    }

    pub(super) fn world_report(
        &mut self,
        diagnostics: &mut Vec<Diagnostic>,
        tick: u64,
        reason_id: &'static str,
        file: &'static str,
        entity: Option<Uuid>,
        message: std::fmt::Arguments<'_>,
    ) {
        self.record(CapacityFault { tick, reason_id, pool: None, dropped: 1 });
        if diagnostics.len() < diagnostics.capacity()
            && let Some(index) = self.notices.iter().position(|d| d.file == file)
        {
            let row = &mut self.notices[index];
            row.entity = entity;
            row.message.clear();
            if std::fmt::write(&mut FixedText(&mut row.message), message).is_ok() {
                diagnostics.push(self.notices.swap_remove(index));
            }
        }
    }

    fn prepared_notice(row: &Diagnostic) -> bool {
        (row.severity == DiagnosticSeverity::Notice
            && matches!(row.file.as_str(), "gameplay events" | "user events"))
            || (WORLD_FILES.contains(&row.file.as_str())
                && row.message.capacity() >= WORLD_MESSAGE_BYTES)
    }

    fn prepared_script(row: &Diagnostic) -> bool {
        row.severity == DiagnosticSeverity::Error
            && row.file.capacity() >= PATH_BYTES
            && row.message.capacity() >= MESSAGE_BYTES
    }

    // Return an unused slot to the departing world when a diagnostic travels
    // with a link. Otherwise repeated visits would silently exhaust its rows.
    pub(super) fn replace_carried(&mut self, next: &mut Self, row: &Diagnostic) {
        if Self::prepared_notice(row)
            && self.notices.len() < self.notices.capacity()
            && let Some(index) = next.notices.iter().position(|d| d.file == row.file)
        {
            self.notices.push(next.notices.swap_remove(index));
        } else if Self::prepared_script(row)
            && self.script_reports.len() < self.script_reports.capacity()
            && let Some(replacement) = next.link_script_reports.pop()
        {
            self.script_reports.push(replacement);
        }
    }

    pub(super) fn replenish_scripts_after_self_link(&mut self) {
        while self.script_reports.len() < self.script_reports.capacity() {
            let Some(row) = self.link_script_reports.pop() else {
                break;
            };
            self.script_reports.push(row);
        }
    }

    pub(super) fn reset(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        self.faults.clear();
        self.missed = 0;
        for diagnostic in diagnostics.drain(..) {
            if self.notices.len() < self.notices.capacity()
                && Self::prepared_notice(&diagnostic)
            {
                self.notices.push(diagnostic);
            } else if Self::prepared_script(&diagnostic) {
                if self.script_reports.len() < self.script_reports.capacity() {
                    self.script_reports.push(diagnostic);
                } else if self.link_script_reports.len() < self.link_script_reports.capacity() {
                    self.link_script_reports.push(diagnostic);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reports_bound_overflow_and_preserve_the_next_tick() {
        let mut world = Runtime::new(&crate::Project::new("Stop".into(), "empty").unwrap()).unwrap();
        world.session.stop_reports.prepare(1);
        let long = "x".repeat(MESSAGE_BYTES + 1);
        for _ in 0..2 {
            let reports = &mut world.session.stop_reports;
            reports.report(None, "a", format_args!("{long}"));
            reports.report(None, "b", format_args!("first"));
            reports.report(None, "c", format_args!("second"));
            world.deliver_stop_reports();
            assert_eq!(world.diagnostics[0].message, "first");
            let fault = world.capacity_faults().0.last().unwrap();
            assert_eq!((fault.reason_id, fault.dropped), ("script_diagnostic_overflow", 2));
            world.tick_diagnostics = world.diagnostics.len();
            world.overflow_notice(false, 1);
            world.session.stop_reports.reclaim(&mut world.diagnostics, &mut world.tick_diagnostics);
            assert_eq!(world.tick_diagnostics()[0].file, "gameplay events");
            world.rewind();
        }
    }

    #[test]
    fn script_reports_bound_text_and_recycle_rows_without_growing() {
        let mut pressure = Pressure::default();
        let mut diagnostics = Vec::new();
        pressure.prepare_scripts(&mut diagnostics);
        let rows = pressure.script_reports.len();
        let capacity = diagnostics.capacity();
        let too_long = "x".repeat(MESSAGE_BYTES + 1);
        for _ in 0..2 {
            pressure.script_error(&mut diagnostics, 3, None, "actor", format_args!("{too_long}"));
            assert!(diagnostics.is_empty());
            assert_eq!(pressure.faults[0].tick, 3);
            for i in 0..rows + 33 {
                pressure.script_error(&mut diagnostics, 4, None, "actor", format_args!("trap {i}"));
            }
            assert_eq!(diagnostics.len(), rows);
            assert_eq!(diagnostics.capacity(), capacity);
            assert_eq!(diagnostics[0].message, "trap 0");
            assert_eq!(pressure.missed, 2);
            pressure.reset(&mut diagnostics);
            assert_eq!(pressure.script_reports.len(), rows);
            assert!(diagnostics.is_empty());
        }
    }
}
