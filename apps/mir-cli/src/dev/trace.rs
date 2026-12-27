//! Save timestamps and player marks share the host wall clock. Only completed
//! presentations enter the latency distribution. All times are microseconds.
use super::{Result, SourceStamp};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

fn micros(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_micros() as u64
}
fn now() -> u64 {
    micros(SystemTime::now())
}

#[derive(Default)]
struct Sample {
    kind: String,
    revision: u64,
    marks: Vec<(String, u64)>,
    detection: Option<Detection>,
    publish_start: Option<u64>,
    hits: u64,
    total: u64,
}
impl Sample {
    fn mark(&mut self, name: &str) {
        self.marks.push((name.into(), now()))
    }
    // A polling player can see the marker while the coordinator is still
    // returning from the rename. The first read bounds publication from above.
    // Preserve the observed return time, and never repair unrelated clock jumps.
    fn reconcile_publication(&mut self) -> Option<u64> {
        let start = self.publish_start?;
        let index = self
            .marks
            .iter()
            .position(|(name, _)| name == "published")?;
        let (name, read) = self.marks.get(index + 1)?;
        if name != "read" {
            return None;
        }
        let read = *read;
        let published = &mut self.marks[index].1;
        if start <= read && read < *published {
            Some(std::mem::replace(published, read))
        } else {
            None
        }
    }

    fn cache(&mut self, v: &Value) {
        if let Some(obj) = v.as_object() {
            for (k, v) in obj {
                if k == "reused" && v.is_boolean() {
                    self.total += 1;
                    self.hits += u64::from(v == true);
                } else {
                    self.cache(v)
                }
            }
        }
    }
}
#[derive(Default, serde::Serialize)]
struct Detection {
    wait_us: u64,
    scan_us: u64,
    refresh_us: u64,
}

struct Completed {
    sample: Sample,
    generation: u64,
    outcome: &'static str,
    player: Value,
}

pub(super) struct Trace {
    folder: PathBuf,
    previous: SourceStamp,
    current: Option<Sample>,
    pending: BTreeMap<u64, Sample>,
    writer: Option<(mpsc::Sender<Completed>, thread::JoinHandle<()>)>,
}

struct Report {
    path: PathBuf,
    #[cfg(windows)]
    staged: Option<(tempfile::NamedTempFile, u8)>,
    events: Vec<Value>,
    stats: BTreeMap<String, (Vec<u64>, u64, u64)>,
}
impl Trace {
    pub fn new(path: PathBuf, folder: &Path) -> Result<Self> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("Create new trace {}: {e}", path.display()))?;
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("mir-dev-trace".into())
            .spawn(move || Report::new(path).run(receiver))
            .map_err(|e| format!("Start trace writer: {e}"))?;
        Ok(Self {
            folder: folder.into(),
            previous: Default::default(),
            current: None,
            pending: Default::default(),
            writer: Some((sender, worker)),
        })
    }
    pub fn detect(
        &mut self,
        stamp: &SourceStamp,
        revision: u64,
        scan: Option<(SystemTime, SystemTime)>,
    ) {
        self.abort("cancelled");
        let mut s = Sample {
            revision,
            ..Default::default()
        };
        let detected = now();
        let changed: Vec<_> = stamp
            .iter()
            .filter(|(p, v)| self.previous.get(*p) != Some(*v))
            .collect();
        s.kind = if self.previous.is_empty() {
            "startup"
        } else if changed.is_empty() {
            "edit-or-delete"
        } else if changed.len() > 1 {
            "batch"
        } else {
            changed[0]
                .0
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or("other")
        }
        .to_owned();
        if !self.previous.is_empty() {
            if let Some(saved) = changed
                .iter()
                .filter_map(|(_, (_, time))| time.map(micros))
                .max()
                .filter(|t| *t <= detected)
            {
                s.marks.push(("save".into(), saved));
                // Keep save -> detect comparable to earlier traces. Break down that
                // interval without adding overlapping events to the timeline.
                if let Some((start, refresh)) = scan {
                    let start = micros(start).clamp(saved, detected);
                    let refresh = micros(refresh).clamp(start, detected);
                    s.detection = Some(Detection {
                        wait_us: start - saved,
                        scan_us: refresh - start,
                        refresh_us: detected - refresh,
                    });
                }
            }
        }
        s.marks.push(("detect".into(), detected));
        self.previous = stamp.clone();
        self.current = Some(s);
    }
    pub fn compiling(&mut self) {
        if let Some(s) = &mut self.current {
            s.mark("compile")
        }
    }
    pub fn compiled(&mut self, report: &mir_project::compiler::BuildReport) {
        if let Some(s) = &mut self.current {
            s.mark("package");
            if let Ok(v) = serde_json::to_value(report) {
                s.cache(&v)
            }
        }
    }
    pub fn publish(&mut self, generation: u64, start: SystemTime) {
        if let Some(mut s) = self.current.take() {
            s.mark("published");
            s.publish_start = Some(micros(start));
            self.pending.insert(generation, s);
        }
    }
    pub fn abort(&mut self, reason: &'static str) {
        if let Some(mut s) = self.current.take() {
            s.mark(reason);
            self.finish(s, 0, reason, Value::Null);
        }
    }
    pub fn collect(&mut self) {
        let mut latest = 0;
        let mut ready = vec![];
        for &n in self.pending.keys() {
            let path = self.folder.join(format!("timing-{n}"));
            if let Ok(bytes) = fs::read(&path) {
                if let Ok(data) = serde_json::from_slice::<Value>(&bytes) {
                    ready.push((n, data));
                    latest = n;
                    let _ = fs::remove_file(path);
                }
            }
        }
        for (n, data) in ready {
            let mut s = self.pending.remove(&n).unwrap();
            if let Ok(marks) = serde_json::from_value::<Vec<(String, u64)>>(data["marks"].clone()) {
                s.marks.extend(marks)
            }
            let outcome =
                if data["presented"] == true && s.marks.last().is_some_and(|m| m.0 == "present") {
                    "presented"
                } else {
                    "failed"
                };
            self.finish(s, n, outcome, data);
        }
        let skipped: Vec<_> = self.pending.range(..latest).map(|(&n, _)| n).collect();
        for n in skipped {
            let s = self.pending.remove(&n).unwrap();
            self.finish(s, n, "cancelled", Value::Null);
        }
    }
    fn finish(&self, sample: Sample, generation: u64, outcome: &'static str, player: Value) {
        if let Some((sender, _)) = &self.writer {
            let _ = sender.send(Completed {
                sample,
                generation,
                outcome,
                player,
            });
        }
    }
}

impl Report {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            #[cfg(windows)]
            staged: None,
            events: vec![],
            stats: Default::default(),
        }
    }

    // Queue just the completed samples. Only this thread serializes the history
    // and flushes it to disk. A batch skips intermediate snapshots, never events.
    fn run(mut self, receiver: mpsc::Receiver<Completed>) {
        loop {
            #[cfg(windows)]
            let next = if self.staged.is_some() {
                match receiver.recv_timeout(super::wake::FALLBACK) {
                    Ok(sample) => Some(sample),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        self.publish_staged();
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                }
            } else {
                receiver.recv().ok()
            };
            #[cfg(not(windows))]
            let next = receiver.recv().ok();
            let Some(sample) = next else { break };
            self.append(sample);
            for sample in receiver.try_iter().take(63) {
                self.append(sample);
            }
            self.write();
        }
        #[cfg(windows)]
        while self.staged.is_some() {
            thread::sleep(std::time::Duration::from_millis(10));
            self.publish_staged();
        }
    }

    fn append(&mut self, completed: Completed) {
        let Completed {
            sample: mut s,
            generation: n,
            outcome,
            player,
        } = completed;
        let publish_return = s.reconcile_publication();
        let args = json!({"generation":n,"revision":s.revision,"change":s.kind,"outcome":outcome,"player":player});
        for pair in s.marks.windows(2) {
            let (name, start) = &pair[0];
            let mut event = json!({"ph":"X","pid":1,"tid":n,"name":name,"ts":start,"dur":pair[1].1.saturating_sub(*start),"args":args});
            if name == "save" && s.detection.is_some() {
                event["args"]["detection"] = json!(s.detection);
            }
            if name == "published"
                && let Some(returned) = publish_return
            {
                event["args"]["publish_return_us"] = returned.into();
            }
            self.events.push(event);
        }
        let end = s.marks.last().unwrap().1;
        self.events
            .push(json!({"ph":"i","s":"t","pid":1,"tid":n,"name":outcome,"ts":end,"args":args}));
        if outcome == "presented" && s.marks.windows(2).all(|p| p[0].1 <= p[1].1) {
            let (times, hits, total) = self.stats.entry(s.kind).or_default();
            times.push(end - s.marks[0].1);
            times.sort_unstable();
            *hits += s.hits;
            *total += s.total;
        }
    }

    fn write(&mut self) {
        let mut summary = BTreeMap::new();
        for (kind, (times, hits, total)) in &self.stats {
            let n = times.len();
            summary.insert(kind,json!({"count":n,"median_us":times[(n-1)/2]+(times[n/2]-times[(n-1)/2])/2,"p95_us":times[(95*n).div_ceil(100)-1],"cache_hit_rate":if *total==0{None}else{Some(*hits as f64 / *total as f64)}}));
        }
        #[derive(serde::Serialize)]
        struct Snapshot<'a> {
            #[serde(rename = "traceEvents")]
            events: &'a [Value],
            summary: &'a BTreeMap<&'a String, Value>,
        }
        let bytes = serde_json::to_vec(&Snapshot {
            events: &self.events,
            summary: &summary,
        })
        .unwrap();
        let summary = serde_json::to_string(&summary).unwrap();
        #[cfg(not(windows))]
        if let Err(e) = mir_project::atomic_write(&self.path, &bytes) {
            eprintln!("mir dev trace: {e}")
        }
        #[cfg(windows)]
        match mir_project::project::stage_atomic_write(&self.path, &bytes) {
            Ok(file) => {
                // Reports are cumulative. Only the newest snapshot needs to survive.
                self.staged = Some((file, 8));
                self.publish_staged();
            }
            Err(e) => eprintln!("mir dev trace: {e}"),
        }
        eprintln!("mir dev trace: {summary}");
    }

    // A reader without FILE_SHARE_DELETE can temporarily block replacement.
    // Retry only the rename on subsequent passes, without sleeping in the build loop.
    #[cfg(windows)]
    fn publish_staged(&mut self) {
        let Some((file, retries)) = self.staged.take() else {
            return;
        };
        if let Err(e) = file.persist(&self.path) {
            if retries > 0 && matches!(e.error.raw_os_error(), Some(5 | 32)) {
                self.staged = Some((e.file, retries - 1));
            } else {
                eprintln!("mir dev trace: {}", e.error);
            }
        }
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        self.collect();
        self.abort("cancelled");
        for (n, s) in std::mem::take(&mut self.pending) {
            self.finish(s, n, "cancelled", Value::Null)
        }
        if let Some((sender, worker)) = self.writer.take() {
            drop(sender);
            if worker.join().is_err() {
                eprintln!("mir dev trace: writer failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn reader_blocking_replacement_does_not_lose_the_last_trace() {
        use std::os::windows::fs::OpenOptionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("trace.json");
        fs::write(&path, []).unwrap();
        let mut trace = Report::new(path.clone());
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ, no delete sharing
            .open(&path)
            .unwrap();
        for n in 1..=2 {
            let sample = Sample {
                kind: "toml".into(),
                marks: vec![("detect".into(), 100), ("present".into(), 200)],
                ..Default::default()
            };
            trace.append(Completed {
                sample,
                generation: n,
                outcome: "presented",
                player: Value::Null,
            });
            trace.write();
            assert!(trace.staged.is_some());
        }
        assert_eq!(reader.metadata().unwrap().len(), 0);
        drop(reader);
        trace.publish_staged();
        assert!(trace.staged.is_none());
        let report: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(report["summary"]["toml"]["count"], 2);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn shutdown_drains_bursts_and_detection_accounts_for_the_whole_interval() {
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("out.json");
        let mut trace = Trace::new(file.clone(), tmp.path()).unwrap();
        let saved = UNIX_EPOCH + Duration::from_secs(1);
        let scan = saved + Duration::from_micros(33);
        let refresh = scan + Duration::from_micros(17);
        for n in 0..=128 {
            let stamp = SourceStamp::from([("a.toml".into(), (n, Some(saved)))]);
            trace.detect(&stamp, n, Some((scan, refresh)));
            trace.publish(n + 1, SystemTime::now());
        }
        // No timing files. Drop must record every outstanding generation as cancelled.
        drop(trace);
        let data: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(data["summary"], json!({}));
        let events = data["traceEvents"].as_array().unwrap();
        assert_eq!(
            events.iter().filter(|e| e["name"] == "cancelled").count(),
            129
        );
        let mut saves = events.iter().filter(|e| e["name"] == "save");
        for n in 2..=129 {
            let event = saves.next().unwrap();
            assert_eq!(event["tid"], n);
            let breakdown = &event["args"]["detection"];
            assert_eq!(breakdown["wait_us"], 33);
            assert_eq!(breakdown["scan_us"], 17);
            assert_eq!(event["dur"], 50 + breakdown["refresh_us"].as_u64().unwrap());
        }
        assert!(saves.next().is_none());
    }

    #[test]
    fn reading_during_marker_publication_preserves_latency_and_the_raw_return_time() {
        let mut report = Report::new("unused".into());
        for (generation, read) in [(1, 776), (2, 499)] {
            report.append(Completed {
                generation,
                outcome: "presented",
                player: Value::Null,
                sample: Sample {
                    kind: "toml".into(),
                    publish_start: Some(500),
                    marks: vec![
                        ("save".into(), 100),
                        ("package".into(), 200),
                        ("published".into(), 1000),
                        ("read".into(), read),
                        ("present".into(), 1500),
                    ],
                    ..Default::default()
                },
            });
        }
        // The 224 us overlap is valid. A read before the call began is not.
        assert_eq!(report.stats["toml"].0, [1400]);
        let event = &report.events[2];
        assert_eq!(event["ts"], 776);
        assert_eq!(event["dur"], 0);
        assert_eq!(event["args"]["publish_return_us"], 1000);
        assert_eq!(report.events[7]["ts"], 1000);
    }

    #[test]
    fn only_presented_samples_contribute_to_statistics() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("out.json");
        let t = Trace::new(file.clone(), tmp.path()).unwrap();
        for (n, duration, outcome) in [
            (1, 100, "presented"),
            (2, 800, "cancelled"),
            (3, 900, "failed"),
            (4, 200, "presented"),
        ] {
            let mut s = Sample {
                kind: "png".into(),
                revision: n,
                marks: vec![("detect".into(), 100), ("present".into(), 100 + duration)],
                ..Default::default()
            };
            s.cache(&json!({"a":{"reused":false},"b":{"reused":true}}));
            t.finish(s, n, outcome, Value::Null);
        }
        drop(t);
        let data: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(
            data["summary"]["png"],
            json!({"median_us":150,"p95_us":200,"count":2,"cache_hit_rate":0.5})
        );
        assert_eq!(data["traceEvents"].as_array().unwrap().len(), 8);
    }
}
