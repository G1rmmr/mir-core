//! Notifications are hints. Source stamps and the atomic generation marker
//! remain authoritative even on shares that drop native events.
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    io::Write,
    path::Path,
    process::ChildStdin,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

pub(super) const SOURCES: [&str; 5] =
    ["mir.project.toml", "scenes", "scripts", "assets", "prefabs"];
pub(super) const FALLBACK: Duration = Duration::from_millis(200);
const SETTLE: Duration = Duration::from_millis(25);

fn relevant(root: &Path, path: &Path) -> bool {
    // Some platforms report paths without the verbatim/canonical prefix.
    let Ok(relative) = path.strip_prefix(root) else {
        return true;
    };
    let mut parts = relative.iter();
    let Some(first) = parts.next() else {
        return true;
    };
    SOURCES.iter().any(|name| first == *name)
        && !parts.any(|part| part == "target" || part == ".git" || part == ".mir")
}

// A missing native watcher should not add a full safety interval to every
// edit in a burst. Back off for idle sessions and costly project scans.
fn poll_delay(native: bool, idle: Duration, work: Duration) -> Duration {
    if native || idle >= Duration::from_secs(2) {
        return FALLBACK;
    }
    // Spend at most about one tenth of the cycle scanning, up to the usual
    // safety interval. Never busy-poll even for a tiny project.
    work.saturating_mul(9).clamp(SETTLE, FALLBACK)
}

pub(super) struct Changes {
    pub sender: SyncSender<()>,
    receiver: Receiver<()>,
    watcher: Option<RecommendedWatcher>,
    last_change: Instant,
    last_wake: Instant,
    #[cfg(windows)]
    quiet_polls: u8,
}

impl Changes {
    pub fn new(root: &Path) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let signal = sender.clone();
        let base = root.to_owned();
        let watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| {
                if let Ok(event) = result {
                    if !event.need_rescan()
                        && (event.kind.is_access()
                            || !event.paths.iter().any(|p| relevant(&base, p)))
                    {
                        return;
                    }
                }
                let _ = signal.try_send(());
            },
            Config::default().with_follow_symlinks(false),
        )
        .and_then(|mut watcher| {
            watcher.watch(root, RecursiveMode::Recursive)?;
            Ok(watcher)
        });
        if let Err(e) = &watcher {
            eprintln!("mir dev: native watch unavailable ({e}); using periodic checks");
        }
        Self {
            sender,
            receiver,
            watcher: watcher.ok(),
            last_change: Instant::now(),
            last_wake: Instant::now(),
            #[cfg(windows)]
            quiet_polls: 0,
        }
    }

    // Even a shared read can race with replacement of the destination on
    // Windows. Keep the metadata scan, but avoid reopening every source after
    // an uneventful timeout. Recheck bytes on every hint and every tenth poll
    // so dropped notifications plus preserved timestamps still recover.
    #[cfg(windows)]
    fn record_poll(&mut self, quiet: bool) {
        self.quiet_polls = if quiet {
            (self.quiet_polls + 1) % 10
        } else {
            0
        };
    }

    #[cfg(windows)]
    pub fn metadata_only(&self) -> bool {
        self.quiet_polls != 0
    }

    pub fn wait(&mut self, changed: bool) {
        let _quiet = if changed {
            self.last_change = Instant::now();
            // A duplicate notification must never count as a second stable
            // observation. The next full stamp picks up all intervening edits.
            thread::sleep(SETTLE);
            let _ = self.receiver.try_recv();
            false
        } else {
            let delay = poll_delay(
                self.watcher.is_some(),
                self.last_change.elapsed(),
                self.last_wake.elapsed(),
            );
            self.receiver.recv_timeout(delay).is_err() && self.watcher.is_some()
        };
        #[cfg(windows)]
        {
            self.record_poll(_quiet);
        }
        self.last_wake = Instant::now();
    }
}

/// An older or custom player may never read stdin. Keep writes off the
/// coordinator thread and coalesce signals rather than queueing revisions.
pub(super) fn publication_pipe(mut input: ChildStdin) -> SyncSender<()> {
    let (signal, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        while receiver.recv().is_ok() {
            if input.write_all(b"\n").is_err() {
                break;
            }
        }
    });
    signal
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_filter_matches_the_stamp_roots() {
        let root = Path::new("game");
        for path in [
            "assets/dev/texture.png",
            "scripts/a.rs",
            "scenes",
            "prefabs/a.json",
            "mir.project.toml",
        ] {
            assert!(relevant(root, &root.join(path)));
        }
        for path in [
            "target/manifest",
            "scripts/target/obj",
            ".git/index",
            ".mir/export",
            "assets/.mir/draft",
            "trace.json",
        ] {
            assert!(!relevant(root, &root.join(path)));
        }
    }
    #[test]
    fn fast_polling_only_applies_to_active_sessions_without_native_events() {
        let active = Duration::from_millis(300);
        let cheap = Duration::from_micros(250);
        assert_eq!(poll_delay(true, active, cheap), FALLBACK);
        assert_eq!(poll_delay(false, active, cheap), SETTLE);
        assert_eq!(
            poll_delay(false, active, Duration::from_millis(8)),
            Duration::from_millis(72)
        );
        assert_eq!(poll_delay(false, active, Duration::MAX), FALLBACK);
        assert_eq!(poll_delay(false, Duration::from_secs(2), cheap), FALLBACK);
    }

    #[cfg(windows)]
    #[test]
    fn quiet_polls_still_check_contents_periodically_and_on_every_hint() {
        let dir = tempfile::tempdir().unwrap();
        let mut changes = Changes::new(dir.path());
        assert!(!changes.metadata_only());
        for _ in 1..10 {
            changes.record_poll(true);
            assert!(changes.metadata_only());
        }
        changes.record_poll(true);
        assert!(!changes.metadata_only());
        changes.record_poll(true);
        changes.sender.try_send(()).unwrap();
        changes.wait(false);
        assert!(!changes.metadata_only());
        changes.record_poll(true);
        changes.wait(true);
        assert!(!changes.metadata_only());
    }

    #[test]
    fn duplicate_hints_do_not_short_circuit_the_stability_check() {
        let dir = tempfile::tempdir().unwrap();
        let mut changes = Changes::new(dir.path());
        changes.sender.try_send(()).unwrap();
        assert!(changes.sender.try_send(()).is_err());
        let start = std::time::Instant::now();
        changes.wait(true);
        assert!(start.elapsed() >= SETTLE);
        assert!(changes.receiver.try_recv().is_err());
    }
}
