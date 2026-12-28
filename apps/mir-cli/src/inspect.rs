//! Local, per-request mailboxes inside the coordinator-owned session directory.
use super::{Args, Result};
use serde_json::{Value, json};
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub fn request(root: &Path, mut args: Value) -> Result<Value> {
    let session = std::fs::read_to_string(root.join("live"))
        .map_err(|_| "No live connection. Start mir dev --inspect with a live-inspect player")?;
    Uuid::parse_str(&session).map_err(|_| "Invalid session")?;
    if args.get("version").is_some_and(|v| v != 1)
        || args.get("session").is_some_and(|v| v != &session)
    {
        return Err("Unsupported version or expired session".into());
    }
    let id = Uuid::new_v4();
    args["session"] = json!(session);
    args["version"] = json!(1);
    let file = root.join(format!("request-{id}"));
    let reply = root.join(format!("reply-{id}"));
    mir_project::atomic_write(
        &file,
        &serde_json::to_vec(&args).map_err(|e| e.to_string())?,
    )?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) && root.is_dir() {
        if reply.is_file() {
            let data = mir_project::read_limited(&reply, 8 * 1024 * 1024);
            let _ = std::fs::remove_file(reply);
            let result: Value = serde_json::from_slice(&data?).map_err(|e| e.to_string())?;
            if result["session"] != session {
                return Err("Session changed".into());
            }
            if let Some(error) = result["error"].as_str() {
                return Err(error.into());
            }
            return Ok(result);
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(file);
    Err("Player disconnected or timed out; command outcome unknown".into())
}

pub fn run(args: Args) -> Result<()> {
    args.exact(1)?;
    let root = args.path(0, "session directory")?;
    let mut call = json!({"action":"inspect"});
    for key in ["action", "entity", "event"] {
        if let Some(val) = args.value(&format!("--{key}")) {
            call[key] = json!(val.to_str().ok_or("Expected UTF-8 inspection argument")?);
        }
    }
    if let Some(n) = args.value("--revision") {
        call["revision"] = json!(
            n.to_string_lossy()
                .parse::<u64>()
                .map_err(|_| "Invalid revision")?
        );
    }
    let watch = args.has("--watch");
    if watch && call["action"] != "inspect" {
        return Err("--watch only accepts inspect".into());
    }
    loop {
        let value = request(&root, call.clone())?;
        call["session"] = value["session"].clone();
        println!("{value}");
        if !watch {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
}
