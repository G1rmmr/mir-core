//! Loopback only. A page pins every relative URL to one completed export.
use super::Result;
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tempfile::TempDir;

type Current = Arc<Mutex<Option<(u64, Arc<TempDir>)>>>;

pub(super) struct Preview {
    runtime: PathBuf,
    current: Current,
}

impl Preview {
    pub(super) fn start(runtime: PathBuf) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("Cannot bind web preview to 127.0.0.1: {e}"))?;
        let host = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        eprintln!("mir dev: http://{host}/ (full reload resets game state)");
        let current = Current::default();
        // Browsers may preconnect and keep an idle connection open.
        for _ in 0..4 {
            let listener = listener.try_clone().map_err(|e| e.to_string())?;
            let current = current.clone();
            let host = host.clone();
            thread::spawn(move || {
                for socket in listener.incoming().flatten() {
                    let _ = serve(socket, &host, &current);
                }
            });
        }
        Ok(Self { runtime, current })
    }

    pub(super) fn build(
        &self,
        project: &mir_engine::Project,
        root: &Path,
        session: &Path,
    ) -> Result<TempDir> {
        let dir = tempfile::tempdir_in(session).map_err(|e| e.to_string())?;
        mir_project::export::web_preview(project, root, &self.runtime, &dir.path().join("site"))?;
        Ok(dir)
    }

    pub(super) fn publish(&self, generation: u64, site: TempDir) {
        let previous = self
            .current
            .lock()
            .unwrap()
            .replace((generation, Arc::new(site)));
        drop(previous);
        eprintln!("mir dev: web generation {generation}; full reload resets game state");
    }
}

fn serve(socket: TcpStream, host: &str, current: &Current) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    respond(&socket, &socket, host, current)
}

fn respond<W: Write>(
    input: impl io::Read,
    mut socket: W,
    host: &str,
    current: &Current,
) -> io::Result<()> {
    let mut lines = BufReader::new(input.take(16384)).lines();
    let Some(line) = lines.next().transpose()? else {
        return Ok(());
    };
    let mut request = line.split_ascii_whitespace();
    if request.next() != Some("GET") {
        return Ok(());
    }
    let path = request.next().unwrap_or("").split('?').next().unwrap();
    let mut valid = false;
    loop {
        let Some(header) = lines.next().transpose()? else {
            return Ok(());
        };
        if header.is_empty() {
            break;
        }
        if let Some((key, value)) = header.split_once(':')
            && key.eq_ignore_ascii_case("host")
        {
            if valid || value.trim() != host {
                return Ok(());
            }
            valid = true;
        }
    }
    if !valid {
        return Ok(());
    }
    let snapshot = current.lock().unwrap().clone();
    let generation = snapshot.as_ref().map_or(0, |s| s.0);
    let reply = |socket: &mut W, status: &str, mime: &str, len: u64| {
        write!(
            socket,
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nCache-Control: no-store\r\nCross-Origin-Resource-Policy: same-origin\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
        )
    };
    if path == "/" || path == "/generation" {
        let (mime, body) = if path == "/" {
            let html = match snapshot {
                Some((_, site)) => fs::read_to_string(site.path().join("site/index.html"))?,
                None => "<!doctype html><head></head><body>Waiting for a successful build…</body>"
                    .into(),
            };
            let dev = format!(
                r#"<base href="/{generation}/"><script>
async function poll() {{
  try {{
    const r = await fetch('/generation', {{cache:'no-store'}});
    if (r.ok && await r.text() !== '{generation}') return location.reload();
  }} catch {{}}
  setTimeout(poll, 350);
}}
setTimeout(poll, 350);
</script>"#
            );
            (
                "text/html; charset=utf-8",
                html.replacen("<head>", &format!("<head>{dev}"), 1),
            )
        } else {
            ("text/plain", generation.to_string())
        };
        reply(&mut socket, "200 OK", mime, body.len() as u64)?;
        return socket.write_all(body.as_bytes());
    }
    if let Some((_, site)) = snapshot
        && let Some(name) = path.strip_prefix(&format!("/{generation}/"))
    {
        let mime = match name {
            "game.json" => "application/json",
            "preview.js" | "runtime-worker.js" | "wasm/mir_web_runtime.js" => "text/javascript",
            "wasm/mir_web_runtime_bg.wasm" => "application/wasm",
            "preview.css" => "text/css",
            "THIRD-PARTY-NOTICES.txt" => "text/plain",
            _ => return reply(&mut socket, "404 Not Found", "text/plain", 0),
        };
        let mut file = fs::File::open(site.path().join("site").join(name))?;
        reply(&mut socket, "200 OK", mime, file.metadata()?.len())?;
        io::copy(&mut file, &mut socket)?;
        return Ok(());
    }
    reply(&mut socket, "404 Not Found", "text/plain", 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise real exports and the HTTP handler even when loopback is forbidden.
    #[test]
    fn stable_exports_without_network() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("game");
        let mut session = mir_project::project::ProjectSession::create(
            &root,
            mir_engine::Project::new("Original".into(), "empty").unwrap(),
        )
        .unwrap();
        fs::write(tmp.path().join("mir_web_runtime.js"), "export default 0;").unwrap();
        fs::write(
            tmp.path().join("mir_web_runtime_bg.wasm"),
            b"\0asm\x01\0\0\0",
        )
        .unwrap();
        let preview = Preview {
            runtime: tmp.path().to_owned(),
            current: Current::default(),
        };
        let get = |path: &str| {
            let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let mut output = Vec::new();
            respond(
                request.as_bytes(),
                &mut output,
                "localhost",
                &preview.current,
            )
            .unwrap();
            String::from_utf8(output).unwrap()
        };
        let publish = |generation, project: &mir_engine::Project| {
            let site = preview.build(project, &root, tmp.path()).unwrap();
            preview.publish(generation, site);
        };
        publish(1, &session.editor.project);
        assert!(get("/").contains("<base href=\"/1/\">"));
        assert!(get("/1/wasm/mir_web_runtime_bg.wasm").contains("application/wasm"));
        for path in [
            "/mir.project.toml",
            "/1/../dev.log",
            "/1/%2e%2e/dev.log",
            "/1/scripts/test.rs",
        ] {
            assert!(get(path).starts_with("HTTP/1.1 404"));
        }
        let manifest = root.join("mir.project.toml");
        let saved = fs::read_to_string(&manifest).unwrap();
        fs::write(&manifest, "[").unwrap();
        assert!(session.refresh_saved_files().is_err());
        assert!(get("/generation").ends_with("\r\n\r\n1"));
        assert!(get("/1/game.json").contains("Original"));
        fs::write(&manifest, saved.replace("Original", "Revised")).unwrap();
        assert!(session.refresh_saved_files().unwrap());
        publish(2, &session.editor.project);
        assert!(get("/1/game.json").starts_with("HTTP/1.1 404"));
        let updated = get("/2/game.json");
        assert!(updated.contains("Cache-Control: no-store") && updated.contains("Revised"));
        assert!(get("/generation").ends_with("\r\n\r\n2"));
    }
}
