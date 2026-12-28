//! Compiled only into explicitly instrumented development players.
use super::debugger::Debugger;
use mir_engine::runtime::Runtime;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) struct Live {
    root: PathBuf,
    session: Uuid,
    control: bool,
    next: Instant,
    revision: u64,
    stop: Option<String>,
    recent: std::collections::VecDeque<Value>,
}
impl Live {
    pub fn new(root: PathBuf, control: bool) -> Self {
        let session = Uuid::new_v4();
        Self {
            root,
            session,
            control,
            next: Instant::now(),
            revision: 1,
            stop: None,
            recent: Default::default(),
        }
    }
    pub fn start(&self) -> std::io::Result<()> {
        fs::write(self.root.join("live"), self.session.to_string())
    }
    pub fn advanced(&mut self, runtime: &Runtime, tick: u64) -> bool {
        let mut hit = false;
        for event in runtime.events.current() {
            let value = json!(event);
            if self.stop.as_ref().is_some_and(|name| {
                value.get(name).is_some()
                    || value == name.as_str()
                    || runtime
                        .events
                        .user_event_json(event)
                        .is_some_and(|(n, _)| n == name)
            }) {
                hit = true;
                self.stop = None;
            }
            if self.recent.len() == 256 {
                self.recent.pop_front();
            }
            self.recent.push_back(
                json!({"tick":tick,"event":value,"user":runtime.events.user_event_json(event)}),
            );
        }
        hit
    }
    fn execute(
        &mut self,
        d: &mut Debugger,
        runtime: &Runtime,
        q: &Value,
    ) -> Result<Value, &'static str> {
        if q["version"] != 1 || q["session"] != self.session.to_string() {
            return Err("Unsupported version or expired session");
        }
        let action = q["action"].as_str().ok_or("Missing action")?;
        if (q.get("revision").is_some() || action != "inspect") && q["revision"] != self.revision {
            return Err("Missing or stale revision");
        }
        let mut data = json!({});
        if action == "inspect" {
            let id = q
                .get("entity")
                .map(|v| serde_json::from_value::<Uuid>(v.clone()))
                .transpose()
                .map_err(|_| "Invalid entity UUID")?;
            let scene = runtime.snapshot();
            let entities: Vec<_> = scene
                .entities
                .iter()
                .filter(|e| id.is_none_or(|key| key == e.id))
                .map(|e| json!({"entity":e,"position":runtime.entity_position_2d(e.id)}))
                .collect();
            data = json!({"removed":id.is_some() && entities.is_empty(),"entities":entities,"count":scene.entities.len(),"events":self.recent});
        } else {
            if !self.control {
                return Err("Read-only session");
            }
            match action {
                "pause" => {
                    d.paused = true;
                    d.steps = 0;
                }
                "resume" => {
                    d.paused = false;
                    d.steps = 0;
                    self.stop = None;
                }
                "step" if d.blocked() => d.steps = 1,
                "break" => {
                    let name = q["event"]
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 64)
                        .ok_or("Expected event name")?;
                    self.stop = Some(name.to_owned());
                    d.paused = false;
                    d.steps = 0;
                }
                _ => return Err("Unknown action or step without pause"),
            }
        }
        Ok(data)
    }
    pub fn poll(&mut self, d: &mut Debugger, runtime: &Runtime, revision: u64) {
        if revision != self.revision {
            self.revision = revision;
            self.recent.clear();
            self.stop = None;
            d.steps = 0;
        }
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + Duration::from_millis(30);
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("request-")?.parse::<Uuid>().ok())
            else {
                continue;
            };
            let mut bytes = Vec::new();
            if let Ok(file) = fs::File::open(entry.path()) {
                let _ = file.take(4097).read_to_end(&mut bytes);
            }
            if fs::remove_file(entry.path()).is_err() {
                continue;
            }
            let mut out = match serde_json::from_slice::<Value>(&bytes) {
                Ok(q) if bytes.len() <= 4096 => self
                    .execute(d, runtime, &q)
                    .unwrap_or_else(|e| json!({"error":e})),
                _ => json!({"error":"Malformed request"}),
            };
            out["source"] = json!("native");
            out["session"] = json!(self.session);
            out["revision"] = json!(revision);
            out["tick"] = json!(d.tick);
            out["paused"] = json!(d.paused);
            if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&self.root) {
                if serde_json::to_writer(&mut tmp, &out).is_ok() && tmp.flush().is_ok() {
                    let _ = tmp.persist(self.root.join(format!("reply-{id}")));
                }
            }
            break;
        }
    }
}
