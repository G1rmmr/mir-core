use super::*;
use crate::tools;
use std::{
    io::{BufReader, PipeReader, PipeWriter},
    thread::JoinHandle,
};

/// Records calls instead of touching a project.
struct Recorder(std::sync::mpsc::Sender<(String, Value)>);

impl Backend for Recorder {
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        self.0.send((name.to_owned(), arguments.clone())).unwrap();
        if name == "read" {
            return Err("Nothing at this pointer".into());
        }
        Ok(json!({"ran": name}))
    }
}

/// The client side of a server running on another thread.
struct Client {
    to_server: PipeWriter,
    from_server: BufReader<PipeReader>,
    calls: Receiver<(String, Value)>,
    server: JoinHandle<io::Result<()>>,
}

impl Client {
    fn start(granted: &[Permission], ask_timeout: Duration) -> Self {
        let (server_input, to_server) = io::pipe().unwrap();
        let (from_server, server_output) = io::pipe().unwrap();
        let (sender, calls) = std::sync::mpsc::channel();
        let config = Config {
            name: "mir-test",
            version: "0.0.0",
            instructions: "Test".into(),
            tools: tools::catalog(),
            required: tools::required_permissions,
            granted: granted.iter().copied().collect(),
            ask_timeout,
        };
        let server = std::thread::spawn(move || {
            serve(Recorder(sender), config, server_input, server_output)
        });
        Self {
            to_server,
            from_server: BufReader::new(from_server),
            calls,
            server,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.to_server, "{message}").unwrap();
    }

    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.from_server.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not a JSON-RPC line: {line:?}"))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.receive()
    }

    fn initialize(&mut self, version: &str, capabilities: Value) {
        let reply = self.request(
            0,
            "initialize",
            json!({"protocolVersion": version, "capabilities": capabilities, "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert_eq!(reply["result"]["protocolVersion"], version);
        assert_eq!(reply["result"]["capabilities"], json!({"tools": {}}));
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn call(&mut self, id: u64, name: &str, arguments: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}}));
    }

    fn finish(self) {
        drop(self.to_server);
        self.server.join().unwrap().unwrap();
    }
}

fn text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {reply}"))
}

#[test]
fn handshake_lists_tools_and_reports_tool_errors_in_band() {
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    assert_eq!(
        client.request(1, "tools/list", json!({}))["error"]["code"],
        -32002
    );
    assert_eq!(client.request(2, "ping", json!({}))["result"], json!({}));
    client.initialize("2025-03-26", json!({}));
    let listed = client.request(3, "tools/list", json!({}));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"apply_edits") && names.contains(&"run"),
        "{names:?}"
    );

    client.call(4, "project_info", json!({}));
    let reply = client.receive();
    assert_eq!(text(&reply), r#"{"ran":"project_info"}"#);
    assert!(reply["result"].get("isError").is_none());
    client.call(5, "read", json!({"pointer": "/x"}));
    let failed = client.receive();
    assert_eq!(failed["result"]["isError"], true);
    assert_eq!(text(&failed), "Nothing at this pointer");

    client.call(6, "launch_missiles", json!({}));
    assert_eq!(client.receive()["error"]["code"], -32602);
    assert_eq!(
        client.request(7, "resources/list", json!({}))["error"]["code"],
        -32601
    );
    client.send(json!("not a request"));
    assert_eq!(client.receive()["error"]["code"], -32600);
    writeln!(client.to_server, "{{broken").unwrap();
    assert_eq!(client.receive()["error"]["code"], -32700);
    client.finish();
}

#[test]
fn a_client_that_cannot_ask_is_refused_and_a_flag_allows() {
    // No elicitation capability: the gated call is refused and never reaches the project.
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    client.initialize("2025-11-25", json!({}));
    client.call(1, "build", json!({}));
    let refused = client.receive();
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        text(&refused).contains("\"build\" permission is off")
            && text(&refused).contains("--allow build"),
        "{}",
        text(&refused)
    );
    client.call(
        2,
        "apply_edits",
        json!({"operations": [{"type": "write_script", "path": "scripts/a.rs", "source": ""}]}),
    );
    assert!(text(&client.receive()).contains("--allow scripts"));
    // An ungated call still runs.
    client.call(
        3,
        "apply_edits",
        json!({"operations": [{"type": "delete"}]}),
    );
    assert_eq!(text(&client.receive()), r#"{"ran":"apply_edits"}"#);
    assert_eq!(
        client
            .calls
            .try_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        ["apply_edits"]
    );
    client.finish();

    // An old protocol version has no elicitation even if the client claims it.
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    client.initialize("2025-03-26", json!({"elicitation": {}}));
    client.call(1, "run", json!({"ticks": 1}));
    assert_eq!(client.receive()["result"]["isError"], true);
    client.finish();

    // A URL-only client cannot show the form.
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    client.initialize("2025-11-25", json!({"elicitation": {"url": {}}}));
    client.call(1, "run", json!({"ticks": 1}));
    assert_eq!(client.receive()["result"]["isError"], true);
    client.finish();

    let mut client = Client::start(&[Permission::Build], DEFAULT_ASK_TIMEOUT);
    client.initialize("2025-11-25", json!({}));
    client.call(1, "build", json!({}));
    assert_eq!(text(&client.receive()), r#"{"ran":"build"}"#);
    client.call(2, "export", json!({"target": "web", "output": "/tmp/x"}));
    assert_eq!(client.receive()["result"]["isError"], true);
    client.finish();
}

#[test]
fn the_user_decides_through_elicitation() {
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    client.initialize(
        "2025-11-25",
        json!({"elicitation": {"form": {}, "url": {}}}),
    );

    // Declined: nothing runs.
    client.call(1, "run", json!({"ticks": 1}));
    let question = client.receive();
    assert_eq!(question["method"], "elicitation/create");
    assert_eq!(question["params"]["mode"], "form");
    assert!(
        question["params"]["message"]
            .as_str()
            .unwrap()
            .contains("run"),
        "{question}"
    );
    assert_eq!(
        question["params"]["requestedSchema"]["properties"]["scope"]["enum"],
        json!(["once", "session"])
    );
    client.send(json!({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "decline"}}));
    let refused = client.receive();
    assert_eq!(refused["id"], 1);
    assert!(
        text(&refused).contains("the user declined"),
        "{}",
        text(&refused)
    );
    assert!(client.calls.try_recv().is_err());

    // Allowed once: this call runs, the next one asks again.
    client.call(2, "run", json!({"ticks": 1}));
    let question = client.receive();
    client.send(json!({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "accept", "content": {"scope": "once"}}}));
    assert_eq!(text(&client.receive()), r#"{"ran":"run"}"#);
    client.call(3, "run", json!({"ticks": 1}));
    let question = client.receive();
    assert_eq!(question["method"], "elicitation/create");

    // While the question is open the server answers pings and holds other requests.
    client.send(json!({"jsonrpc": "2.0", "id": 90, "method": "ping"}));
    assert_eq!(
        client.receive(),
        json!({"jsonrpc": "2.0", "id": 90, "result": {}})
    );
    client.call(91, "project_info", json!({}));
    client.send(json!({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "accept", "content": {"scope": "session"}}}));
    assert_eq!(client.receive()["id"], 3);
    assert_eq!(client.receive()["id"], 91);

    // Allowed for the session: no further question for this permission, others still ask.
    client.call(4, "run", json!({"ticks": 1}));
    assert_eq!(client.receive()["id"], 4);
    client.call(5, "build", json!({}));
    let question = client.receive();
    assert_eq!(question["method"], "elicitation/create");
    client.send(json!({"jsonrpc": "2.0", "id": question["id"], "error": {"code": -32603, "message": "no UI"}}));
    assert_eq!(client.receive()["result"]["isError"], true);

    // Cancelling the tool call withdraws the question.
    client.call(6, "build", json!({}));
    let question = client.receive();
    client.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 6}}),
    );
    let withdrawn = client.receive();
    assert_eq!(withdrawn["method"], "notifications/cancelled");
    assert_eq!(withdrawn["params"]["requestId"], question["id"]);
    assert!(text(&client.receive()).contains("cancelled"));

    let ran: Vec<String> = client.calls.try_iter().map(|(name, _)| name).collect();
    assert_eq!(ran, ["run", "run", "project_info", "run"]);
    client.finish();
}

#[test]
fn an_unanswered_question_times_out_as_a_refusal() {
    let mut client = Client::start(&[], Duration::from_millis(50));
    // 2025-06-18 declares elicitation as an empty object and has no mode field.
    client.initialize("2025-06-18", json!({"elicitation": {}}));
    client.call(1, "export", json!({"target": "web", "output": "/tmp/x"}));
    let question = client.receive();
    assert_eq!(question["method"], "elicitation/create");
    assert!(question["params"].get("mode").is_none());
    let withdrawn = client.receive();
    assert_eq!(withdrawn["params"]["requestId"], question["id"]);
    let refused = client.receive();
    assert!(
        text(&refused).contains("did not answer in time"),
        "{}",
        text(&refused)
    );
    // A late answer is ignored and the server keeps working.
    client.send(json!({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "accept", "content": {"scope": "session"}}}));
    assert_eq!(client.request(2, "ping", json!({}))["result"], json!({}));
    assert!(client.calls.try_recv().is_err());
    client.finish();
}

#[test]
fn a_message_of_exactly_the_limit_is_served_and_a_longer_line_is_refused() {
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    client.initialize("2025-06-18", json!({}));
    let head = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{"p":""#;
    let tail = r#""}}"#;
    let padded = |bytes: usize| format!("{head}{}{tail}", "x".repeat(bytes - head.len() - tail.len()));
    let exact = padded(MAX_MESSAGE_BYTES);
    assert_eq!(exact.len(), MAX_MESSAGE_BYTES);
    writeln!(client.to_server, "{exact}").unwrap();
    assert_eq!(client.receive(), json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
    // A \r\n line ending does not count either; the writer blocks once the pipe is full,
    // so it gets its own thread.
    let mut writer = client.to_server.try_clone().unwrap();
    let written = std::thread::spawn(move || write!(writer, "{exact}\r\n").unwrap());
    assert_eq!(client.receive(), json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
    written.join().unwrap();
    // One byte over, ended by its newline: refused without swallowing the next message.
    let over = padded(MAX_MESSAGE_BYTES + 1);
    let mut writer = client.to_server.try_clone().unwrap();
    let written = std::thread::spawn(move || writeln!(writer, "{over}").unwrap());
    assert_eq!(client.receive()["error"]["code"], -32600);
    written.join().unwrap();
    assert_eq!(client.request(3, "ping", json!({}))["result"], json!({}));

    let long = padded(MAX_MESSAGE_BYTES + 4096);
    let mut writer = client.to_server.try_clone().unwrap();
    let written = std::thread::spawn(move || writeln!(writer, "{long}").unwrap());
    let refused = client.receive();
    written.join().unwrap();
    assert_eq!(refused["error"]["code"], -32600);
    assert_eq!(refused["id"], Value::Null);
    // The server keeps reading after the discarded line.
    assert_eq!(client.request(2, "ping", json!({}))["result"], json!({}));
    client.finish();
}

#[test]
fn a_repeated_initialize_says_the_session_is_initialized() {
    let mut client = Client::start(&[], DEFAULT_ASK_TIMEOUT);
    let params = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}});
    assert!(client.request(1, "initialize", params.clone())["result"].is_object());
    let early = client.request(2, "initialize", params.clone());
    client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let late = client.request(3, "initialize", params);
    for reply in [early, late] {
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(reply["error"]["message"].as_str().unwrap().contains("already initialized"));
    }
    client.finish();
}
