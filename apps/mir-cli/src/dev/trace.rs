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
        if let Err(e) = mir_project::atomic_write(&self.path, &serde_json::to_vec(&report).unwrap())
        {
            eprintln!("mir dev trace: {e}")
        }
        eprintln!("mir dev trace: {}", report["summary"]);
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        self.collect();
        self.abort("cancelled");
        for (n, s) in std::mem::take(&mut self.pending) {
            self.finish(s, n, "cancelled", Value::Null)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
