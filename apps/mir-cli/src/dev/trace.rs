//! Save timestamps and player marks share the host wall clock. Only completed
//! presentations enter the latency distribution. All times are microseconds.
use super::{Result, SourceStamp};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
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
    hits: u64,
    total: u64,
}
impl Sample {
    fn mark(&mut self, name: &str) {
        self.marks.push((name.into(), now()))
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
pub(super) struct Trace {
    path: PathBuf,
    #[cfg(windows)]
    staged: Option<(tempfile::NamedTempFile, u8)>,
    folder: PathBuf,
    previous: SourceStamp,
    current: Option<Sample>,
    pending: BTreeMap<u64, Sample>,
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
        Ok(Self {
            path,
            #[cfg(windows)]
            staged: None,
            folder: folder.into(),
            previous: Default::default(),
            current: None,
            pending: Default::default(),
            events: vec![],
            stats: Default::default(),
        })
    }
    pub fn detect(&mut self, stamp: &SourceStamp, revision: u64) {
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
    pub fn publish(&mut self, generation: u64) {
        if let Some(mut s) = self.current.take() {
            s.mark("published");
            self.pending.insert(generation, s);
        }
    }
    pub fn abort(&mut self, reason: &str) {
        if let Some(mut s) = self.current.take() {
            s.mark(reason);
            self.finish(s, 0, reason, Value::Null);
        }
    }
    pub fn collect(&mut self) {
        #[cfg(windows)]
        self.publish_staged();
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
    fn finish(&mut self, s: Sample, n: u64, outcome: &str, player: Value) {
        let args = json!({"generation":n,"revision":s.revision,"change":s.kind,"outcome":outcome,"player":player});
        for pair in s.marks.windows(2) {
            let (name, start) = &pair[0];
            self.events.push(json!({"ph":"X","pid":1,"tid":n,"name":name,"ts":start,"dur":pair[1].1.saturating_sub(*start),"args":args}));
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
        let mut summary = BTreeMap::new();
        for (kind, (times, hits, total)) in &self.stats {
            let n = times.len();
            summary.insert(kind,json!({"count":n,"median_us":times[(n-1)/2]+(times[n/2]-times[(n-1)/2])/2,"p95_us":times[(95*n).div_ceil(100)-1],"cache_hit_rate":if *total==0{None}else{Some(*hits as f64 / *total as f64)}}));
        }
        let report = json!({"traceEvents":self.events,"summary":summary});
        let bytes = serde_json::to_vec(&report).unwrap();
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
        eprintln!("mir dev trace: {}", report["summary"]);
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
        #[cfg(windows)]
        while self.staged.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(10));
            self.publish_staged();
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
        let mut trace = Trace::new(path.clone(), tmp.path()).unwrap();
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
            trace.finish(sample, n, "presented", Value::Null);
            trace.collect();
            assert!(trace.staged.is_some());
        }
        assert_eq!(reader.metadata().unwrap().len(), 0);
        drop(reader);
        trace.collect();
        assert!(trace.staged.is_none());
        let report: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(report["summary"]["toml"]["count"], 2);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn only_presented_samples_contribute_to_statistics() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("out.json");
        let mut t = Trace::new(file.clone(), tmp.path()).unwrap();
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
        let data: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(
            data["summary"]["png"],
            json!({"median_us":150,"p95_us":200,"count":2,"cache_hit_rate":0.5})
        );
        assert_eq!(data["traceEvents"].as_array().unwrap().len(), 8);
    }
}
