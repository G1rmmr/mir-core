//! MCP over newline-delimited JSON-RPC, as the stdio transport defines it.
//!
//! Only JSON-RPC messages go to the output. A tool call that needs a permission
//! the user has not granted pauses while the server asks the client to put the
//! question to the user (`elicitation/create`). A client that cannot ask gets a
//! refusal, never a silent yes.
use crate::Permission;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, VecDeque},
    io::{self, BufRead, Read, Write},
    sync::mpsc::{Receiver, RecvTimeoutError, sync_channel},
    time::{Duration, Instant},
};

/// Largest accepted message, matching the editor bridge.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// How long a permission question waits for the user before it counts as a refusal.
pub const DEFAULT_ASK_TIMEOUT: Duration = Duration::from_secs(600);

const VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
/// The first protocol version with `elicitation/create`.
const ELICITATION_SINCE: &str = "2025-06-18";

/// Where tool calls run: a project opened in this process, or an editor reached over a bridge.
pub trait Backend {
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String>;
}

pub struct Config {
    pub name: &'static str,
    pub version: &'static str,
    pub instructions: String,
    pub tools: Vec<Value>,
    /// The permissions a call needs, decided from its name and arguments alone.
    /// [`crate::tools::required_permissions`] covers the tools of this crate.
    pub required: fn(&str, &Value) -> Vec<Permission>,
    /// Permissions granted up front, normally by `--allow`.
    pub granted: BTreeSet<Permission>,
    pub ask_timeout: Duration,
}

enum Line {
    Message(Vec<u8>),
    TooLong,
}

enum Decision {
    Once,
    Session,
    Refused(String),
}

struct Server<B, W> {
    backend: B,
    output: W,
    input: Receiver<Line>,
    /// Requests that arrived while a permission question was open.
    queued: VecDeque<Value>,
    config: Config,
    version: Option<&'static str>,
    initialized: bool,
    /// The client declared form elicitation for a protocol version that has it.
    can_ask: bool,
    asked: u64,
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The reply to a line over [`MAX_MESSAGE_BYTES`]. Its ID is unknown because the line
/// was discarded unread.
fn too_long() -> Value {
    error(
        &Value::Null,
        -32600,
        "Message exceeds 1 MiB and was discarded",
    )
}

fn tool_error(id: &Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": {"isError": true, "content": [{"type": "text", "text": message}]}})
}

impl<B: Backend, W: Write> Server<B, W> {
    fn send(&mut self, message: &Value) -> io::Result<()> {
        // serde_json never emits a raw newline, so one message is one line.
        serde_json::to_writer(&mut self.output, message)?;
        self.output.write_all(b"\n")?;
        self.output.flush()
    }

    fn run(&mut self) -> io::Result<()> {
        loop {
            let message = match self.queued.pop_front() {
                Some(message) => message,
                None => match self.input.recv() {
                    Ok(Line::Message(bytes)) => match serde_json::from_slice(&bytes) {
                        Ok(message) => message,
                        Err(_) => {
                            self.send(&error(&Value::Null, -32700, "Parse error"))?;
                            continue;
                        }
                    },
                    Ok(Line::TooLong) => {
                        self.send(&too_long())?;
                        continue;
                    }
                    Err(_) => return Ok(()),
                },
            };
            if let Some(reply) = self.handle(message)? {
                self.send(&reply)?;
            }
        }
    }

    fn handle(&mut self, request: Value) -> io::Result<Option<Value>> {
        let id = request.get("id").cloned();
        let Some(method) = request["method"]
            .as_str()
            .filter(|_| request["jsonrpc"] == "2.0")
        else {
            // A response to a question that already timed out has no method; drop it.
            if id.is_some() && (request.get("result").is_some() || request.get("error").is_some()) {
                return Ok(None);
            }
            return Ok(Some(error(
                &id.unwrap_or(Value::Null),
                -32600,
                "Invalid Request",
            )));
        };
        let Some(id) = id else {
            if method == "notifications/initialized" && self.version.is_some() {
                self.initialized = true;
            }
            return Ok(None);
        };
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Ok(Some(error(&id, -32600, "Invalid id")));
        }
        let params = &request["params"];
        let result = match method {
            "initialize" if self.version.is_none() => {
                let Some(requested) = params["protocolVersion"].as_str() else {
                    return Ok(Some(error(&id, -32602, "Missing protocolVersion")));
                };
                let version = VERSIONS
                    .into_iter()
                    .find(|version| *version == requested)
                    .unwrap_or(VERSIONS[VERSIONS.len() - 1]);
                self.version = Some(version);
                // An empty elicitation object means form mode; 2025-11-25 clients may list modes.
                self.can_ask = version >= ELICITATION_SINCE
                    && params["capabilities"]["elicitation"]
                        .as_object()
                        .is_some_and(|modes| modes.is_empty() || modes.contains_key("form"));
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": self.config.name, "version": self.config.version},
                    "instructions": self.config.instructions,
                })
            }
            "initialize" => {
                return Ok(Some(error(
                    &id,
                    -32600,
                    "This MCP session is already initialized",
                )));
            }
            "ping" => json!({}),
            _ if !self.initialized => {
                return Ok(Some(error(&id, -32002, "Initialize the MCP session first")));
            }
            "tools/list" => json!({"tools": self.config.tools}),
            "tools/call" => return self.call(&id, params).map(Some),
            _ => return Ok(Some(error(&id, -32601, "Method not found"))),
        };
        Ok(Some(json!({"jsonrpc": "2.0", "id": id, "result": result})))
    }

    fn call(&mut self, id: &Value, params: &Value) -> io::Result<Value> {
        let Some(name) = params["name"].as_str() else {
            return Ok(error(id, -32602, "Missing tool name"));
        };
        if !self.config.tools.iter().any(|tool| tool["name"] == name) {
            return Ok(error(id, -32602, "Unknown tool"));
        }
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return Ok(error(id, -32602, "Expected arguments object"));
        }
        for permission in (self.config.required)(name, &arguments) {
            if self.config.granted.contains(&permission) {
                continue;
            }
            match self.ask(id, name, permission)? {
                Decision::Once => (),
                Decision::Session => {
                    self.config.granted.insert(permission);
                }
                Decision::Refused(reason) => {
                    return Ok(tool_error(
                        id,
                        &format!(
                            "The \"{}\" permission is off and {reason}. Nothing was done. To allow it up front, start the server with --allow {}.",
                            permission.name(),
                            permission.name()
                        ),
                    ));
                }
            }
        }
        Ok(match self.backend.call(name, arguments) {
            Ok(value) => {
                json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": value.to_string()}]}})
            }
            Err(message) => tool_error(id, &message),
        })
    }

    /// Put a permission question to the user through the client and wait for the answer.
    fn ask(&mut self, call: &Value, tool: &str, permission: Permission) -> io::Result<Decision> {
        if !self.can_ask {
            return Ok(Decision::Refused(
                "this client cannot ask the user for it".into(),
            ));
        }
        self.asked += 1;
        let question = json!(format!("mir-permission-{}", self.asked));
        let mut params = json!({
            "message": format!(
                "MIR: allow the {tool} tool to {}? This is the \"{}\" permission, which is off by default.",
                permission.summary(),
                permission.name()
            ),
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "title": "Allow for",
                        "description": "once: this call only. session: until this MCP server exits.",
                        "enum": ["once", "session"],
                    },
                },
                "required": ["scope"],
            },
        });
        if self
            .version
            .is_some_and(|version| version > ELICITATION_SINCE)
        {
            params["mode"] = json!("form");
        }
        self.send(&json!({"jsonrpc": "2.0", "id": question, "method": "elicitation/create", "params": params}))?;
        let deadline = Instant::now() + self.config.ask_timeout;
        loop {
            let line = match self
                .input
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    self.withdraw(&question, "The question timed out")?;
                    return Ok(Decision::Refused("the user did not answer in time".into()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Client closed during a permission question",
                    ));
                }
            };
            let Line::Message(bytes) = line else {
                self.send(&too_long())?;
                continue;
            };
            let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
                self.send(&error(&Value::Null, -32700, "Parse error"))?;
                continue;
            };
            match message["method"].as_str() {
                None if message["id"] == question => {
                    return Ok(match message["result"]["action"].as_str() {
                        Some("accept") if message["result"]["content"]["scope"] == "session" => {
                            Decision::Session
                        }
                        Some("accept") => Decision::Once,
                        Some("decline") => Decision::Refused("the user declined".into()),
                        Some("cancel") => {
                            Decision::Refused("the user dismissed the question".into())
                        }
                        _ => Decision::Refused("the client could not ask the user".into()),
                    });
                }
                // A stale answer to an earlier question.
                None => (),
                Some("ping") if message.get("id").is_some() => {
                    self.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result": {}}))?;
                }
                Some("notifications/cancelled") if message["params"]["requestId"] == *call => {
                    self.withdraw(&question, "The tool call was cancelled")?;
                    return Ok(Decision::Refused("the call was cancelled".into()));
                }
                Some(_) if message.get("id").is_some() => self.queued.push_back(message),
                Some(_) => (),
            }
        }
    }

    fn withdraw(&mut self, question: &Value, reason: &str) -> io::Result<()> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": question, "reason": reason},
        }))
    }
}

/// The length of a line without its \n and one \r before it.
fn message_length(line: &[u8]) -> usize {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line).len()
}

/// Serve MCP until the input closes. Reading happens on its own thread so that a
/// permission question can time out.
pub fn serve<B: Backend>(
    backend: B,
    config: Config,
    input: impl Read + Send + 'static,
    output: impl Write,
) -> io::Result<()> {
    let (sender, receiver) = sync_channel(16);
    std::thread::spawn(move || {
        let mut reader = io::BufReader::new(input);
        loop {
            let mut line = Vec::new();
            // The limit counts the message, not its line ending, \n or \r\n.
            let limit = MAX_MESSAGE_BYTES as u64 + 2;
            match reader.by_ref().take(limit).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if message_length(&line) > MAX_MESSAGE_BYTES => {
                    // Drop the rest of the line without buffering it and keep serving. A
                    // line read up to its newline has no rest.
                    let ended = line.last() != Some(&b'\n')
                        && matches!(reader.skip_until(b'\n'), Ok(0) | Err(_));
                    if sender.send(Line::TooLong).is_err() || ended {
                        break;
                    }
                }
                Ok(_) if line.iter().all(u8::is_ascii_whitespace) => (),
                Ok(_) => {
                    if sender.send(Line::Message(line)).is_err() {
                        break;
                    }
                }
            }
        }
    });
    Server {
        backend,
        output,
        input: receiver,
        queued: VecDeque::new(),
        config,
        version: None,
        initialized: false,
        can_ask: false,
        asked: 0,
    }
    .run()
}

#[cfg(test)]
mod tests;
