//! Behaviour of the mutation approval gate over stdio.
//!
//! These tests drive the released executable and answer server-to-client
//! `elicitation/create` requests, so the gate is exercised exactly as a client
//! observes it. No live SQL Server is used: a loopback peer that closes every
//! accepted connection makes an attempted connection fail deterministically,
//! and a counting peer proves that a refused mutation never connected at all.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod support;

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
/// Grace period that lets an unexpected background connection become visible.
const CONNECTION_GRACE: Duration = Duration::from_millis(100);
const VALUE_MARKER: &str = "approval-value-marker-1f4b";
const FILTER_MARKER: &str = "approval-filter-marker-8c2d";
/// Distinct, non-secret detail fixtures: one marker per JSON scalar type plus a
/// string whose value needs escaping. The negative number cannot match a
/// timestamp or a duration in the audit trail.
const DETAIL_VALUE_TEXT: &str = "approval-detail-value-5b7e";
const DETAIL_FILTER_TEXT: &str = "approval-detail-filter-2c9a";
const DETAIL_ESCAPE_TEXT: &str =
    "approval-detail-escape quote\" slash\\ newline\ntab\tbell\u{7} next-line\u{85} bidi\u{202e}";
const DETAIL_NUMBER: i64 = -867_530_912;
const DETAIL_PREFIX: &str = "approval-detail";
/// The protocol era the inline client negotiates in its `server/discover`
/// opener and repeats in the `_meta` of every request.
const INLINE_PROTOCOL_VERSION: &str = "2026-07-28";
/// What opencode 2.4.2 answers when a server-to-client request does not belong
/// to the connection's protocol era; the strict client below models exactly
/// that rejection instead of answering a version-less prompt.
const ERA_REJECTION: &str =
    "Dropped inbound request 'elicitation/create': not servable on this connection's protocol era";

/// Loopback peer that counts every accepted TCP connection and closes it, so an
/// attempted database connection is both visible and harmless.
struct CountingPeer {
    port: u16,
    accepted: Arc<AtomicUsize>,
}

impl CountingPeer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind the counting peer");
        let port = listener.local_addr().expect("counting peer address").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                match incoming {
                    Ok(stream) => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, accepted }
    }

    fn attempts(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Yolo {
    Off,
    Flag,
    Env,
    EnvFalse,
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Result<Value, String>>,
    audit: Arc<Mutex<Vec<String>>>,
    /// The full `initialize` response, which carries the discovery instructions.
    initialize: Value,
    next_id: u64,
}

impl Server {
    /// Start the released binary and initialize with or without the elicitation
    /// client capability, which is what decides whether approval is possible.
    fn start(mode: &str, port: u16, yolo: Yolo, elicitation: bool) -> Self {
        let mut server = Self::spawn(mode, port, yolo);
        let initialize = server.request_initialize(elicitation);
        server.initialize = initialize;
        server
    }

    /// Start the released binary for a 2026-07-28 client: it never sends
    /// `initialize`, it opens with `server/discover`, and it repeats the client
    /// context and capabilities in the `_meta` of every request.
    fn start_inline(mode: &str, port: u16, yolo: Yolo, capability: bool) -> Self {
        let mut server = Self::spawn(mode, port, yolo);
        let response = server.request_with_meta("server/discover", json!({}), capability);
        assert!(
            response.get("error").is_none(),
            "server/discover failed: {response}"
        );
        server
    }

    fn spawn(mode: &str, port: u16, yolo: Yolo) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mssql-mcp"));
        support::clear_env(&mut command)
            .env("MSSQL_USER", "sa")
            .env("MSSQL_PASSWORD", "test-password")
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--database",
                "test",
                "--timeout-seconds",
                "1",
                "--mode",
                mode,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match yolo {
            Yolo::Off => {}
            Yolo::Flag => {
                command.arg("--yolo");
            }
            Yolo::Env => {
                command.env("MSSQL_MCP_YOLO", "true");
            }
            Yolo::EnvFalse => {
                command.env("MSSQL_MCP_YOLO", "false");
            }
        }
        let mut child = command.spawn().expect("spawn MCP server");
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = child.stdout.take().expect("server stdout");
        let stderr = child.stderr.take().expect("server stderr");
        let audit = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::clone(&audit);
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                lines.lock().expect("audit lines").push(line);
            }
        });
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let parsed = line
                    .map_err(|error| format!("failed to read server stdout: {error}"))
                    .and_then(|line| {
                        if line.trim().is_empty() {
                            return Ok(None);
                        }
                        let message = serde_json::from_str::<Value>(&line)
                            .map_err(|error| format!("non-JSON server output: {error}: {line}"))?;
                        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                            return Err(format!("non JSON-RPC server output: {line}"));
                        }
                        Ok(Some(message))
                    });
                match parsed {
                    Ok(None) => {}
                    Ok(Some(message)) => {
                        if sender.send(Ok(message)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            messages,
            audit,
            initialize: Value::Null,
            next_id: 1,
        }
    }

    /// The request `_meta` a 2026-07-28 client repeats on every request, with
    /// or without the form elicitation claim.
    fn request_meta(capability: bool) -> Value {
        let mut capabilities = json!({"roots": {}});
        if capability {
            capabilities["elicitation"] = json!({"form": {}, "url": {}});
        }
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {
                "name": "mcp-approval-inline",
                "version": "0.1.0",
            },
            "io.modelcontextprotocol/clientCapabilities": capabilities,
        })
    }

    fn send_request_with_meta(&mut self, method: &str, mut params: Value, capability: bool) -> u64 {
        params["_meta"] = Self::request_meta(capability);
        self.send_request(method, params)
    }

    fn request_with_meta(&mut self, method: &str, params: Value, capability: bool) -> Value {
        let id = self.send_request_with_meta(method, params, capability);
        self.response(id)
    }

    fn request_initialize(&mut self, elicitation: bool) -> Value {
        let capabilities = if elicitation {
            json!({"elicitation": {}})
        } else {
            json!({})
        };
        self.initialize_claims(capabilities, "mcp-approval-test", "0.1.0")
    }

    fn initialize_claims(&mut self, capabilities: Value, name: &str, version: &str) -> Value {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": capabilities,
                "clientInfo": {"name": name, "version": version}
            }),
        );
        assert!(
            response.get("error").is_none(),
            "initialize failed: {response}"
        );
        self.notify("notifications/initialized", json!({}));
        response
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        self.response(id)
    }

    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("server stdin is open");
        serde_json::to_writer(&mut *stdin, &message).expect("encode client message");
        stdin.write_all(b"\n").expect("write client message");
        stdin.flush().expect("flush client message");
    }

    fn next_message(&mut self) -> Value {
        match self.messages.recv_timeout(RESPONSE_TIMEOUT) {
            Ok(Ok(message)) => message,
            Ok(Err(error)) => panic!("{error}"),
            Err(RecvTimeoutError::Timeout) => {
                panic!("timed out after {RESPONSE_TIMEOUT:?} waiting for a server message")
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("server closed stdout before sending the expected message")
            }
        }
    }

    /// Wait for the response with `id`; an unsolicited server request is a test
    /// failure because only the gate may ask the client for something.
    fn response(&mut self, id: u64) -> Value {
        loop {
            let message = self.next_message();
            if message.get("method").is_some() {
                panic!("unexpected server request while waiting for response {id}: {message}");
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
    }

    fn await_elicitation(&mut self) -> Value {
        let message = self.next_message();
        assert_eq!(
            message.get("method").and_then(Value::as_str),
            Some("elicitation/create"),
            "expected an elicitation request, got: {message}"
        );
        assert!(
            message.get("id").is_some(),
            "an elicitation request needs an id: {message}"
        );
        message
    }

    fn answer(&mut self, request: &Value, result: Value) {
        let id = request
            .get("id")
            .cloned()
            .unwrap_or_else(|| panic!("server request without an id: {request}"));
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn begin_tool_call(&mut self, name: &str, arguments: Value) -> u64 {
        self.send_request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    /// Retry a call the server answered with `input_required`, echoing the
    /// round's state and the client's answer, as a 2026-07-28 client does.
    fn begin_retry_with_meta(
        &mut self,
        name: &str,
        arguments: Value,
        state: &str,
        responses: Value,
    ) -> u64 {
        self.send_request_with_meta(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
                "requestState": state,
                "inputResponses": responses,
            }),
            true,
        )
    }

    /// The same retry on an `initialize`-era connection: no per-request `_meta`,
    /// so nothing but the echoed state can establish what is being answered.
    fn begin_retry(&mut self, name: &str, arguments: Value, state: &str, responses: Value) -> u64 {
        self.send_request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
                "requestState": state,
                "inputResponses": responses,
            }),
        )
    }

    /// A retry that carries the round's state but no `inputResponses`: it is
    /// still an unanswered round, not an empty approval.
    fn begin_retry_without_responses(&mut self, name: &str, arguments: Value, state: &str) -> u64 {
        self.send_request_with_meta(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
                "requestState": state,
            }),
            true,
        )
    }

    /// A retry that carries answers but no `requestState`: nothing names the
    /// prepared operation they claim to answer.
    fn begin_retry_without_state(&mut self, name: &str, arguments: Value, responses: Value) -> u64 {
        self.send_request_with_meta(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
                "inputResponses": responses,
            }),
            true,
        )
    }

    fn begin_tool_call_with_meta(&mut self, name: &str, arguments: Value, capability: bool) -> u64 {
        self.send_request_with_meta(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            capability,
        )
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let id = self.begin_tool_call(name, arguments);
        self.result(id)
    }

    fn call_tool_with_meta(&mut self, name: &str, arguments: Value, capability: bool) -> Value {
        let id = self.begin_tool_call_with_meta(name, arguments, capability);
        self.result(id)
    }

    fn result(&mut self, id: u64) -> Value {
        let response = self.response(id);
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call failed: {response}"))
    }

    /// Results of several in-flight calls, in the order they arrive. A response
    /// for another id is kept, because concurrent calls may finish in any order.
    fn results(&mut self, ids: &[u64]) -> Vec<Value> {
        let mut pending = ids.to_vec();
        let mut results = Vec::new();
        while !pending.is_empty() {
            let message = self.next_message();
            assert!(
                message.get("method").is_none(),
                "unexpected server request while waiting for concurrent results: {message}"
            );
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if let Some(position) = pending.iter().position(|candidate| *candidate == id) {
                pending.remove(position);
                results.push(
                    message
                        .get("result")
                        .cloned()
                        .unwrap_or_else(|| panic!("tools/call failed: {message}")),
                );
            }
        }
        results
    }

    /// `tool_call` audit records for `tool`, once at least `expected` exist.
    fn audit_records(&self, tool: &str, expected: usize) -> Vec<Value> {
        let needle = format!("\"tool\":\"{tool}\"");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let records = self
                .audit
                .lock()
                .expect("audit lines")
                .iter()
                .filter(|line| line.contains("\"event\":\"tool_call\"") && line.contains(&needle))
                .map(|line| serde_json::from_str(line).expect("audit record is JSON"))
                .collect::<Vec<Value>>();
            if records.len() >= expected {
                return records;
            }
            assert!(
                Instant::now() < deadline,
                "fewer than {expected} tool_call audit records for {tool}: {:?}",
                self.audit.lock().expect("audit lines")
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The most recent audit line for `tool`, once the server has written it.
    fn audit_record(&self, tool: &str) -> Value {
        self.audit_records(tool, 1)
            .pop()
            .expect("at least one tool_call audit record")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
    }
}

fn approval_error(result: &Value) -> &Value {
    assert_eq!(
        result["isError"], true,
        "expected a structured tool error, got {result}"
    );
    result
        .get("structuredContent")
        .filter(|error| error.is_object())
        .unwrap_or_else(|| panic!("tool error without structured content: {result}"))
}

/// The protocol era a server-to-client request declares, or `None` when it
/// carries no version at all.
fn prompt_protocol_version(request: &Value) -> Option<&str> {
    request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str()
}

fn error_text(result: &Value) -> &str {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tool error without text: {result}"))
}

/// One Multi Round-Trip Request round as the client sees it: the form request
/// the client must render and the opaque state it must echo back with the
/// answer, keyed by the identifier the server chose for that request.
struct Round {
    key: String,
    request: Value,
    state: String,
}

impl Round {
    /// The answer a client sends for this round's one request.
    fn answer(&self, answer: Value) -> Value {
        one_response(&self.key, answer)
    }

    fn message(&self) -> &str {
        self.request["params"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("the round's form carries no message: {}", self.request))
    }
}

fn one_response(key: &str, answer: Value) -> Value {
    let mut responses = serde_json::Map::new();
    responses.insert(key.to_owned(), answer);
    Value::Object(responses)
}

/// The `input_required` result a 2026-07-28 client must see instead of a
/// server-to-client prompt it would drop: exactly one form request plus the
/// opaque state that binds the retry to this prepared operation.
fn input_required(result: &Value) -> Round {
    assert_eq!(
        result["resultType"], "input_required",
        "a 2026-07-28 client must be asked in the tool result: {result}"
    );
    let requests = result["inputRequests"]
        .as_object()
        .unwrap_or_else(|| panic!("input_required without inputRequests: {result}"));
    assert_eq!(
        requests.len(),
        1,
        "one prepared operation asks exactly one question: {result}"
    );
    let (key, request) = requests
        .iter()
        .next()
        .expect("an input_required result carries one request");
    let state = result["requestState"]
        .as_str()
        .unwrap_or_else(|| panic!("input_required without a requestState: {result}"));
    Round {
        key: key.clone(),
        request: request.clone(),
        state: state.to_owned(),
    }
}

/// The refusal of a mutation without a trusted human channel: an error that
/// offers no model-callable answer and never reaches SQL Server.
fn approval_unavailable(result: &Value) -> &Value {
    let error = approval_error(result);
    assert_eq!(error["code"], "approval_unavailable", "{result}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{result}");
    assert_eq!(error["retryable"], false, "{result}");
    let reply = result.to_string();
    for relay in ["approval_token", "approval_decision", "approval_required"] {
        assert!(
            !reply.contains(relay),
            "the model-facing relay leaked {relay:?}: {reply}"
        );
    }
    error
}

#[test]
fn initialize_instructions_explain_the_gate_without_changing_it() {
    for mode in ["write", "both"] {
        let peer = CountingPeer::start();
        let mut server = Server::start(mode, peer.port, Yolo::Off, false);
        let instructions = server.initialize["result"]["instructions"]
            .as_str()
            .unwrap_or_else(|| {
                panic!(
                    "{mode}: initialize carries no instructions: {}",
                    server.initialize
                )
            });
        for expected in ["approval", "elicitation", "--yolo"] {
            assert!(
                instructions.contains(expected),
                "{mode}: the instructions must name {expected:?}: {instructions}"
            );
        }
        // Discovery is not a bypass: the same client is still refused.
        let result = server.call_tool(
            "insert_row",
            json!({"table": {"name": "Items"}, "values": {"id": 1}}),
        );
        approval_unavailable(&result);
        thread::sleep(CONNECTION_GRACE);
        assert_eq!(
            peer.attempts(),
            0,
            "{mode}: an unapproved mutation must not connect"
        );
    }

    // Read mode advertises the same discovery text it can actually honour.
    let server = Server::start("read", support::unique_loopback_port(), Yolo::Off, false);
    let instructions = server.initialize["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("read: no instructions: {}", server.initialize));
    assert!(
        instructions.contains("--yolo") && instructions.contains("read"),
        "read: the instructions must describe the read-only contract: {instructions}"
    );
}

#[test]
fn a_client_without_the_form_capability_is_refused_without_connecting() {
    let peer = CountingPeer::start();
    let mut server = Server::start("write", peer.port, Yolo::Off, false);
    let result = server.call_tool(
        "insert_row",
        json!({"table": {"schema": "sales", "name": "Items"}, "values": {"id": 1}}),
    );
    let error = approval_unavailable(&result);
    assert!(
        error["action"]
            .as_str()
            .is_some_and(|action| action.contains("elicitation") && action.contains("--yolo")),
        "the refusal must name the operator choices: {result}"
    );
    assert_eq!(error_text(&result), error["message"], "{result}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "a refused mutation must not reach SQL Server"
    );
    let audit = server.audit_record("insert_row");
    assert_eq!(audit["approval"], "unavailable", "{audit}");
    assert_eq!(audit["code"], "approval_unavailable", "{audit}");
    assert_eq!(audit["status"], "error", "{audit}");
    assert!(
        audit.get("approval_token_id").is_none(),
        "no relay label exists: {audit}"
    );
    assert!(
        audit.get("affected_rows").is_none(),
        "nothing ran, so no row count exists: {audit}"
    );
    assert_eq!(audit["scope"], json!({"schema": "sales", "table": "Items"}));
}

#[test]
fn a_stdio_client_still_needs_the_elicitation_capability() {
    let peer = CountingPeer::start();
    let mut server = Server::start("write", peer.port, Yolo::Off, false);
    let result = server.call_tool(
        "insert_row",
        json!({"table": {"name": "Items"}, "values": {"id": 1}}),
    );
    approval_unavailable(&result);
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "no native form support means no approval"
    );
    assert_eq!(server.audit_record("insert_row")["approval"], "unavailable");
}

#[test]
fn legacy_request_metadata_cannot_invent_a_handshake_capability() {
    let mut server = Server::start("write", 9, Yolo::Off, false);
    let response = server.request(
        "tools/call",
        json!({
            "name": "insert_row",
            "arguments": {"table": {"name": "Items"}, "values": {"id": 1}},
            "_meta": {"io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}}
        }),
    );
    approval_unavailable(&response["result"]);
    assert_eq!(server.audit_record("insert_row")["approval"], "unavailable");
}

#[test]
fn a_modern_request_cannot_reuse_a_legacy_handshake_form_claim() {
    let mut server = Server::start("write", 9, Yolo::Off, true);
    let response = server.request_with_meta(
        "tools/call",
        json!({
            "name": "insert_row",
            "arguments": {"table": {"name": "Items"}, "values": {"id": 1}}
        }),
        false,
    );
    approval_unavailable(&response["result"]);
    assert_eq!(server.audit_record("insert_row")["approval"], "unavailable");
}

#[test]
fn approval_policy_legacy_session_rejects_a_conflicting_request_era() {
    let db = CountingPeer::start();
    let mut server = Server::start("write", db.port, Yolo::Off, false);
    let result = server.call_tool_with_meta("query", json!({"sql": "SELECT 1"}), true);
    approval_unavailable(&result);
    assert_eq!(server.audit_record("query")["approval"], "unavailable");
    assert_eq!(db.attempts(), 0);
}

#[test]
fn approval_policy_a_second_initialize_cannot_replace_the_handshake() {
    let db = CountingPeer::start();
    let mut server = Server::start("write", db.port, Yolo::Off, false);
    let response = server.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"elicitation": {}},
            "clientInfo": {"name": "mcp-approval-test", "version": "0.1.0"}
        }),
    );
    assert!(response["error"].is_object(), "{response}");
    approval_unavailable(&server.call_tool("query", json!({"sql": "SELECT 1"})));
    assert_eq!(db.attempts(), 0);
}

#[test]
fn approval_policy_pre_elicitation_protocol_has_no_channel() {
    let db = CountingPeer::start();
    let mut server = Server::spawn("write", db.port, Yolo::Off);
    let response = server.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"elicitation": {}},
            "clientInfo": {"name": "mcp-approval-test", "version": "0.1.0"}
        }),
    );
    assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
    server.notify("notifications/initialized", json!({}));
    approval_unavailable(&server.call_tool("query", json!({"sql": "SELECT 1"})));
    assert_eq!(server.audit_record("query")["approval"], "unavailable");
    assert_eq!(db.attempts(), 0);
}

#[test]
fn approval_policy_inline_empty_elicitation_object_requests_a_form() {
    let db = CountingPeer::start();
    let mut server = Server::start_inline("write", db.port, Yolo::Off, false);
    let mut meta = Server::request_meta(false);
    meta["io.modelcontextprotocol/clientCapabilities"]["elicitation"] = json!({});
    let response = server.request(
        "tools/call",
        json!({
            "name": "query", "arguments": {"sql": "SELECT 1"}, "_meta": meta
        }),
    );
    input_required(&response["result"]);
    assert_eq!(db.attempts(), 0);
}

#[test]
fn claimed_legacy_forms_are_pushed_independently_of_host_identity_and_decline_is_final() {
    for (name, version) in [
        ("codex", "0.172"),
        ("claude-code", "unknown"),
        ("unlisted-host", "1"),
    ] {
        let mut server = Server::spawn("write", 9, Yolo::Off);
        server.initialize_claims(json!({"elicitation": {"form": {}}}), name, version);
        let id = server.begin_tool_call(
            "insert_row",
            json!({"table": {"name": "Items"}, "values": {"id": 1}}),
        );
        let prompt = server.await_elicitation();
        server.answer(&prompt, json!({"action": "decline"}));
        let response = server.response(id);
        assert_eq!(
            approval_error(&response["result"])["code"],
            "approval_denied"
        );
        assert_eq!(server.audit_record("insert_row")["approval"], "denied");
    }
}

#[test]
fn no_form_and_url_only_hosts_have_no_approval_channel() {
    for capabilities in [json!({}), json!({"elicitation": {"url": {}}})] {
        let mut server = Server::spawn("write", 9, Yolo::Off);
        server.initialize_claims(capabilities, "unlisted-host", "1");
        let result = server.call_tool(
            "insert_row",
            json!({"table": {"name": "Items"}, "values": {"id": 1}}),
        );
        approval_unavailable(&result);
        assert_eq!(server.audit_record("insert_row")["approval"], "unavailable");
    }
}

#[test]
fn an_unlisted_modern_host_gets_a_round_and_decline_is_final() {
    let mut server = Server::start_inline("write", 9, Yolo::Off, true);
    let arguments = json!({"table": {"name": "Items"}, "values": {"id": 1}});
    let mut meta = Server::request_meta(true);
    meta["io.modelcontextprotocol/clientInfo"] = json!({"name": "unlisted-host", "version": "1"});
    let response = server.request(
        "tools/call",
        json!({"name": "insert_row", "arguments": arguments, "_meta": meta}),
    );
    let round = input_required(&response["result"]);
    let id = server.begin_retry_with_meta(
        "insert_row",
        arguments,
        &round.state,
        one_response(&round.key, json!({"action": "decline"})),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "approval_denied"
    );
    assert_eq!(server.audit_record("insert_row")["approval"], "denied");
}

#[test]
fn relay_arguments_are_rejected_before_the_gate() {
    let peer = CountingPeer::start();
    let mut server = Server::start("write", peer.port, Yolo::Off, false);
    let statement = json!({"table": {"name": "Items"}, "values": {"id": 1}});
    for arguments in [
        json!({"approval_token": "0123456789abcdef0123456789abcdef", "approval_decision": "grant"}),
        json!({"approval_token": "0123456789abcdef0123456789abcdef", "approval_decision": "deny"}),
        json!({"approval_token": "0123456789abcdef0123456789abcdef"}),
        json!({"approval_decision": "grant"}),
    ] {
        let mut retry = statement.clone();
        for (key, value) in arguments.as_object().expect("object arguments") {
            retry[key] = value.clone();
        }
        let result = server.call_tool("insert_row", retry);
        assert_eq!(
            approval_error(&result)["code"],
            "invalid_arguments",
            "{arguments}: {result}"
        );
        assert_eq!(
            approval_error(&result)["mutation_outcome"],
            "not_attempted",
            "{arguments}: {result}"
        );
    }
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "no refusal may reach SQL Server");
}

#[test]
fn accepting_the_prompt_reaches_the_database_after_approval() {
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start("both", port, Yolo::Off, true);
    let id = server.begin_tool_call(
        "update_rows",
        json!({
            "table": {"schema": "sales", "name": "Items"},
            "values": {"label": VALUE_MARKER, "qty": 2},
            "filters": {"id": 7, "region": FILTER_MARKER},
        }),
    );
    let request = server.await_elicitation();
    let params = &request["params"];
    let message = params["message"]
        .as_str()
        .unwrap_or_else(|| panic!("approval prompt without a message: {request}"));
    for expected in [
        "update_rows",
        r#"schema "sales", table "Items""#,
        "label",
        "qty",
        "id",
        "region",
        r#""label":"approval-value-marker-1f4b""#,
        r#""qty":2"#,
        r#""id":7"#,
        r#""region":"approval-filter-marker-8c2d""#,
        "100",
    ] {
        assert!(
            message.contains(expected),
            "the prompt must name {expected:?}: {message}"
        );
    }
    for leaked in ["UPDATE", "SET ", "@P1", "127.0.0.1", "test-password"] {
        assert!(
            !message.contains(leaked),
            "the prompt leaked {leaked:?}: {message}"
        );
    }
    assert_eq!(
        params["requestedSchema"]["type"], "object",
        "elicitation requires an object schema: {request}"
    );
    assert_eq!(
        prompt_protocol_version(&request),
        Some("2025-06-18"),
        "the prompt must declare the version negotiated by initialize: {request}"
    );
    assert!(
        params["_meta"].get("progressToken").is_some(),
        "declaring the era must keep rmcp's progress token: {request}"
    );
    assert_eq!(
        params["requestedSchema"]["properties"]["confirm"]["type"], "boolean",
        "the typed answer must ask for a boolean confirmation: {request}"
    );
    assert!(
        params["requestedSchema"]["required"]
            .as_array()
            .is_some_and(|required| required.contains(&json!("confirm"))),
        "the confirmation must be required: {request}"
    );

    server.answer(
        &request,
        json!({"action": "accept", "content": {"confirm": true}}),
    );
    let response = server.response(id);
    let result = &response["result"];
    let error = approval_error(result);
    assert_eq!(
        error["code"], "connection_failed",
        "approval must precede the connection: {response}"
    );
    assert_eq!(error["mutation_outcome"], "not_attempted", "{response}");
    assert_eq!(
        server.audit_record("update_rows")["approval"],
        "granted",
        "the audit trail must record the granted approval"
    );
}

#[test]
fn structured_mutation_approval_shows_exact_details_without_logging_them() {
    let peer = CountingPeer::start();
    let mut server = Server::start("both", peer.port, Yolo::Off, true);

    // Deterministic JSON: keys follow the validated BTreeMap order, string
    // values keep their escapes, numbers/bools/null keep their JSON types.
    let insert_values = format!(
        r#"{{"cleared":null,"enabled":true,"note":"approval-detail-escape quote\" slash\\ newline\ntab\tbell\u0007 next-line\u0085 bidi\u202e","qty":{DETAIL_NUMBER},"sku":"{DETAIL_VALUE_TEXT}"}}"#
    );
    let update_values = format!(r#"{{"balance":0,"cleared":null,"sku":"{DETAIL_VALUE_TEXT}"}}"#);
    let update_filters = format!(
        r#"{{"enabled":false,"id":{DETAIL_NUMBER},"missing":null,"region":"{DETAIL_FILTER_TEXT}"}}"#
    );
    let delete_filters =
        format!(r#"{{"id":{DETAIL_NUMBER},"missing":null,"region":"{DETAIL_FILTER_TEXT}"}}"#);

    let cases = [
        (
            "insert_row",
            json!({
                "table": {"schema": "sales", "name": "Items"},
                "values": {
                    "sku": DETAIL_VALUE_TEXT,
                    "qty": DETAIL_NUMBER,
                    "enabled": true,
                    "cleared": null,
                    "note": DETAIL_ESCAPE_TEXT,
                },
            }),
            vec![
                insert_values,
                "none (no existing rows are matched)".to_owned(),
            ],
        ),
        (
            "update_rows",
            json!({
                "table": {"schema": "sales", "name": "Items"},
                "values": {"sku": DETAIL_VALUE_TEXT, "balance": 0, "cleared": null},
                "filters": {
                    "id": DETAIL_NUMBER,
                    "region": DETAIL_FILTER_TEXT,
                    "missing": null,
                    "enabled": false,
                },
            }),
            vec![update_values, update_filters],
        ),
        (
            "delete_rows",
            json!({
                "table": {"schema": "sales", "name": "Items"},
                "filters": {
                    "id": DETAIL_NUMBER,
                    "region": DETAIL_FILTER_TEXT,
                    "missing": null,
                },
            }),
            vec![
                delete_filters,
                "none (no column values are written)".to_owned(),
            ],
        ),
    ];

    for (tool, arguments, expected) in cases {
        let id = server.begin_tool_call(tool, arguments);
        let request = server.await_elicitation();
        let message = request["params"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: the approval form has no message: {request}"));
        for fragment in &expected {
            assert!(
                message.contains(fragment),
                "{tool}: the prompt must show {fragment:?}: {message}"
            );
        }
        for expected in [
            "Values to write (JSON; null is SQL NULL, \"null\" is text)",
            "Filters (equality predicates joined with AND; JSON null matches SQL NULL)",
            "At most 100 rows are targeted; a larger change is rolled back.",
            tool,
            r#"schema "sales", table "Items""#,
        ] {
            assert!(
                message.contains(expected),
                "{tool}: the prompt must state {expected:?}: {message}"
            );
        }
        assert!(
            message.chars().all(|character| !character.is_control()),
            "{tool}: a raw control character can misrepresent the request: {message}"
        );
        for raw_sql in ["INSERT INTO", "UPDATE TOP", "DELETE TOP", "@P1"] {
            assert!(
                !message.contains(raw_sql),
                "{tool}: the structured form must not carry SQL: {message}"
            );
        }

        // Decline after reading the form: nothing may reach the database and
        // the details may not travel back through the tool result or the log.
        server.answer(&request, json!({"action": "decline"}));
        let response = server.response(id);
        let result = &response["result"];
        let error = approval_error(result);
        assert_eq!(error["code"], "approval_denied", "{tool}: {response}");
        assert_eq!(
            error["mutation_outcome"], "not_attempted",
            "{tool}: {response}"
        );
        assert_eq!(error["retryable"], false, "{tool}: {response}");
        assert_eq!(error_text(result), error["message"], "{tool}: {response}");
        let reply = response.to_string();
        assert!(
            !reply.contains(DETAIL_PREFIX),
            "{tool}: the tool result echoed the approval values: {reply}"
        );
        assert!(
            !reply.contains(&DETAIL_NUMBER.to_string()),
            "{tool}: the tool result echoed the approval number: {reply}"
        );

        let audit = server.audit_record(tool);
        assert_eq!(audit["approval"], "denied", "{tool}: {audit}");
        let audit_text = server.audit.lock().expect("audit lines").join("\n");
        assert!(
            !audit_text.contains(DETAIL_PREFIX),
            "{tool}: the audit trail echoed the approval values: {audit_text}"
        );
        assert!(
            !audit_text.contains(&DETAIL_NUMBER.to_string()),
            "{tool}: the audit trail echoed the approval number: {audit_text}"
        );

        thread::sleep(CONNECTION_GRACE);
        assert_eq!(
            peer.attempts(),
            0,
            "{tool}: a declined mutation must not connect"
        );
    }
}

#[test]
fn declining_cancelling_or_rejecting_the_prompt_refuses_without_connecting() {
    for answer in [
        json!({"action": "decline"}),
        json!({"action": "cancel"}),
        json!({"action": "accept", "content": [true]}),
        json!({"action": "accept", "content": {"confirm": false}}),
    ] {
        let peer = CountingPeer::start();
        let mut server = Server::start("write", peer.port, Yolo::Off, true);
        let id = server.begin_tool_call(
            "delete_rows",
            json!({"table": {"name": "Items"}, "filters": {"id": 1}}),
        );
        let request = server.await_elicitation();
        server.answer(&request, answer.clone());
        let response = server.response(id);
        let result = &response["result"];
        let error = approval_error(result);
        assert_eq!(error["code"], "approval_denied", "{answer}: {response}");
        assert_eq!(error["mutation_outcome"], "not_attempted", "{answer}");
        assert_eq!(error["retryable"], false, "{answer}");
        assert!(
            error["action"]
                .as_str()
                .is_some_and(|action| !action.is_empty()),
            "{answer}: denial without guidance: {response}"
        );
        assert_eq!(error_text(result), error["message"], "{answer}: {response}");
        thread::sleep(CONNECTION_GRACE);
        assert_eq!(
            peer.attempts(),
            0,
            "{answer}: a refused mutation must not connect"
        );
        assert_eq!(
            server.audit_record("delete_rows")["approval"],
            "denied",
            "{answer}: the audit trail must record the refusal"
        );
    }
}

#[test]
fn cancelling_a_tool_call_with_pending_approval_does_not_connect() {
    let peer = CountingPeer::start();
    let mut server = Server::start("write", peer.port, Yolo::Off, true);
    let id = server.begin_tool_call(
        "delete_rows",
        json!({"table": {"name": "Items"}, "filters": {"id": 1}}),
    );
    server.await_elicitation();
    server.notify(
        "notifications/cancelled",
        json!({"requestId": id, "reason": "test"}),
    );

    // A cancelled request may not get a response. The audit record confirms
    // the handler observed cancellation before the unanswered prompt timed out.
    let audit = server.audit_record("delete_rows");
    assert_eq!(audit["approval"], "denied", "{audit}");
    assert_eq!(audit["code"], "approval_denied", "{audit}");

    let response = server.request("tools/list", json!({}));
    assert!(
        response["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "delete_rows")),
        "the server must still respond to tools/list: {response}"
    );
    assert_eq!(peer.attempts(), 0, "a cancelled mutation must not connect");
}

#[test]
fn yolo_skips_the_prompt_and_reaches_the_database() {
    for yolo in [Yolo::Flag, Yolo::Env] {
        let (port, _peer) = support::dropping_peer();
        // The client cannot elicit, so the call must ask instead of reaching the
        // database layer.
        let mut server = Server::start("write", port, yolo, false);
        let result = server.call_tool(
            "insert_row",
            json!({"table": {"name": "Items"}, "values": {"id": 1}}),
        );
        let error = approval_error(&result);
        assert_eq!(
            error["code"], "connection_failed",
            "{yolo:?} must reach the database layer: {result}"
        );
        assert_eq!(error["mutation_outcome"], "not_attempted", "{yolo:?}");
        assert_eq!(
            server.audit_record("insert_row")["approval"],
            "yolo",
            "{yolo:?}: the audit trail must record the bypass"
        );
    }

    // The environment variable is a boolean: an explicit false keeps the gate
    // on instead of being treated as present.
    let peer = CountingPeer::start();
    let mut server = Server::start("write", peer.port, Yolo::EnvFalse, false);
    let result = server.call_tool(
        "insert_row",
        json!({"table": {"name": "Items"}, "values": {"id": 1}}),
    );
    approval_unavailable(&result);
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "MSSQL_MCP_YOLO=false must not let the mutation connect"
    );
}

#[test]
fn validation_rejections_are_reported_before_the_gate() {
    let mut server = Server::start("write", support::unique_loopback_port(), Yolo::Off, true);
    let result = server.call_tool(
        "insert_row",
        json!({"table": {"name": "Items"}, "values": {}}),
    );
    let error = approval_error(&result);
    assert_eq!(error["code"], "invalid_input", "{result}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{result}");
}

#[test]
fn read_tools_never_ask_for_approval() {
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start("read", port, Yolo::Off, true);
    let result = server.call_tool(
        "select_rows",
        json!({"table": {"name": "Items"}, "columns": ["id"], "limit": 5}),
    );
    let error = approval_error(&result);
    assert_eq!(error["code"], "connection_failed", "{result}");
    assert!(
        error.get("mutation_outcome").is_none(),
        "a read must not report a mutation outcome: {result}"
    );
    assert!(
        server.audit_record("select_rows").get("approval").is_none(),
        "a read record must not carry an approval outcome"
    );
}

/// The removed `--trust-elicitation` flag left no gate behind it: on stdio an
/// advertised form capability alone makes the server ask, and a refusal at that
/// prompt keeps the statement away from SQL Server.
#[test]
fn an_advertised_capability_alone_is_prompted_on_stdio() {
    let peer = CountingPeer::start();
    let mut server = Server::start("both", peer.port, Yolo::Off, true);
    let id = server.begin_tool_call(
        "delete_rows",
        json!({"table": {"schema": "dbo", "name": "Items"}, "filters": {"id": 1}}),
    );
    let request = server.await_elicitation();
    assert_eq!(request["params"]["mode"], "form", "{request}");
    assert_eq!(
        request["params"]["requestedSchema"]["properties"]["confirm"]["type"], "boolean",
        "{request}"
    );
    assert!(
        request["params"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("delete_rows")),
        "the prompt must name the tool: {request}"
    );
    server.answer(&request, json!({"action": "decline"}));
    let result = server.response(id)["result"].clone();
    let error = approval_error(&result);
    assert_eq!(error["code"], "approval_denied", "{result}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{result}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "a declined prompt must never connect");
    assert_eq!(server.audit_record("delete_rows")["approval"], "denied");
}

/// A 2026-07-28 client never sends `initialize`: it states its capabilities in
/// the `_meta` of every request instead, and that claim must reach the same
/// single gate and the same human question — asked in the tool result, because
/// this era dropped server-to-client requests from `tools/call`.
#[test]
fn an_inline_client_meta_capability_is_asked_in_the_tool_result() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("both", peer.port, Yolo::Off, true);
    let arguments = json!({"table": {"schema": "dbo", "name": "Items"}, "filters": {"id": 1}});
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    assert_eq!(round.request["params"]["mode"], "form", "{}", round.request);
    assert_eq!(
        round.request["params"]["requestedSchema"]["properties"]["confirm"]["type"], "boolean",
        "{}",
        round.request
    );
    assert!(
        round.message().contains("delete_rows"),
        "the question must name the tool: {}",
        round.message()
    );
    let id = server.begin_retry_with_meta(
        "delete_rows",
        arguments,
        &round.state,
        round.answer(json!({"action": "decline"})),
    );
    let result = server.result(id);
    let error = approval_error(&result);
    assert_eq!(error["code"], "approval_denied", "{result}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{result}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "a declined question must never connect");
    let audit = server.audit_record("delete_rows");
    assert_eq!(audit["approval"], "denied", "{audit}");
    assert_eq!(audit["code"], "approval_denied", "{audit}");
}

/// A strict 2026-07-28 client refuses anything that does not belong to its
/// negotiated era, exactly as opencode 2.4.2 does. The question now travels
/// inside the tool result, and it still declares that era, so a client that
/// checks the version of what it renders accepts it instead of dropping it.
#[test]
fn a_strict_era_client_accepts_the_round_and_its_answer_is_honoured() {
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start_inline("both", port, Yolo::Off, true);
    let arguments = json!({"table": {"schema": "dbo", "name": "Items"}, "values": {"id": 1}});
    let round = input_required(&server.call_tool_with_meta("insert_row", arguments.clone(), true));

    // The measured era check, not an assumption that the client renders the
    // form: a question that declares another era is not servable, so it must
    // declare this connection's own.
    match prompt_protocol_version(&round.request) {
        Some(INLINE_PROTOCOL_VERSION) => {}
        other => panic!(
            "{ERA_REJECTION}: the round declared {other:?} instead of {INLINE_PROTOCOL_VERSION}"
        ),
    }

    let id = server.begin_retry_with_meta(
        "insert_row",
        arguments,
        &round.state,
        round.answer(json!({"action": "accept", "content": {"confirm": true}})),
    );
    let response = server.response(id);
    let result = &response["result"];
    let error = approval_error(result);
    assert_eq!(
        error["code"], "connection_failed",
        "the strict client's answer must be honoured, not refused: {response}"
    );
    assert_eq!(
        server.audit_record("insert_row")["approval"],
        "granted",
        "the audit trail must record the granted approval"
    );
}

/// The same 2026-07-28 client without the form claim keeps the fail-closed
/// refusal: an absent capability is not a capability, and nothing connects.
#[test]
fn an_inline_client_without_the_meta_capability_is_refused_without_connecting() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, false);
    let result = server.call_tool_with_meta(
        "insert_row",
        json!({"table": {"schema": "sales", "name": "Items"}, "values": {"id": 1}}),
        false,
    );
    let error = approval_unavailable(&result);
    assert!(
        error["action"]
            .as_str()
            .is_some_and(|action| action.contains("elicitation") && action.contains("--yolo")),
        "the refusal must name the operator choices: {result}"
    );
    assert_eq!(error_text(&result), error["message"], "{result}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "a capability the request never claimed must not connect"
    );
    let audit = server.audit_record("insert_row");
    assert_eq!(audit["approval"], "unavailable", "{audit}");
    assert_eq!(audit["code"], "approval_unavailable", "{audit}");
}

/// Revision 2026-07-28 removed server-to-client push requests: a modern client
/// drops `elicitation/create`, so the gate answers the call with a Multi Round
/// Trip Request instead. The result must carry the same approval question the
/// push prompt carries, plus an opaque state, and it must open no connection.
#[test]
fn a_modern_client_is_asked_with_a_form_request_instead_of_a_push_prompt() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("both", peer.port, Yolo::Off, true);
    let result = server.call_tool_with_meta(
        "update_rows",
        json!({
            "table": {"schema": "sales", "name": "Items"},
            "values": {"label": VALUE_MARKER, "qty": 2},
            "filters": {"id": 7, "region": FILTER_MARKER},
        }),
        true,
    );
    let round = input_required(&result);
    assert_eq!(
        round.request["method"], "elicitation/create",
        "the round must hold a form elicitation: {result}"
    );
    assert_eq!(
        round.request["params"]["mode"], "form",
        "the round asks for the native form: {result}"
    );
    let message = round.message();
    for expected in [
        "update_rows",
        r#"schema "sales", table "Items""#,
        r#""label":"approval-value-marker-1f4b""#,
        r#""qty":2"#,
        r#""id":7"#,
        r#""region":"approval-filter-marker-8c2d""#,
        "At most 100 rows are targeted; a larger change is rolled back.",
    ] {
        assert!(
            message.contains(expected),
            "the round must name {expected:?}: {message}"
        );
    }
    for leaked in ["UPDATE", "SET ", "@P1", "127.0.0.1", "test-password"] {
        assert!(
            !message.contains(leaked),
            "the round leaked {leaked:?}: {message}"
        );
    }
    assert_eq!(
        round.request["params"]["requestedSchema"]["properties"]["confirm"]["type"], "boolean",
        "the typed answer must ask for a boolean confirmation: {result}"
    );
    assert!(
        round.request["params"]["requestedSchema"]["required"]
            .as_array()
            .is_some_and(|required| required.contains(&json!("confirm"))),
        "the confirmation must be required: {result}"
    );
    assert_eq!(
        round.request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
        INLINE_PROTOCOL_VERSION,
        "the round declares the connection's era like the push prompt does: {result}"
    );

    // Opaque, unguessable and unrelated to the operation's contents.
    assert!(
        round.state.len() >= 32,
        "the state must carry enough entropy to be unguessable: {result}"
    );
    assert!(
        round
            .state
            .chars()
            .all(|character| character.is_ascii_hexdigit()),
        "the state is an opaque token: {result}"
    );
    for leaked in [VALUE_MARKER, FILTER_MARKER, "Items", "update_rows"] {
        assert!(
            !round.state.contains(leaked),
            "the state must not disclose {leaked:?}: {result}"
        );
    }
    assert_ne!(
        round.state, round.key,
        "the answer key and the state are separate handles: {result}"
    );

    // Nothing ran, and no decision exists to record yet.
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "asking for input must not reach SQL Server"
    );
    let audit = server.audit.lock().expect("audit lines").join("\n");
    assert!(
        !audit.contains("\"tool\":\"update_rows\""),
        "an unanswered round records no decision: {audit}"
    );
}

/// The raw `query` batch is shown in the round exactly as the push prompt shows
/// it, and a confirmed retry is what reaches the database.
#[test]
fn a_modern_query_round_carries_the_exact_batch() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let sql = "CREATE PROCEDURE dbo.usp_approval @a int, @b int AS SELECT @a + @b AS total";
    let round = input_required(&server.call_tool_with_meta("query", json!({"sql": sql}), true));
    assert!(
        round.message().contains(sql),
        "the round must carry the exact batch: {}",
        round.message()
    );
    assert!(
        round.message().contains("no row limit"),
        "the round must state the batch has no row limit: {}",
        round.message()
    );
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "asking must not run the batch");

    // The same prepared operation, confirmed on a peer that records a connect.
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start_inline("write", port, Yolo::Off, true);
    let round = input_required(&server.call_tool_with_meta("query", json!({"sql": sql}), true));
    let id = server.begin_retry_with_meta(
        "query",
        json!({"sql": sql}),
        &round.state,
        round.answer(json!({"action": "accept", "content": {"confirm": true}})),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "connection_failed",
        "a confirmed retry must reach the database layer: {response}"
    );
    assert_eq!(server.audit_record("query")["approval"], "granted");
}

/// The measured 2026-07-28 host sends `action: "accept"` for both answers and
/// only the typed `confirm` value separates yes from no, so the retry must
/// require both.
#[test]
fn a_modern_retry_runs_only_when_it_is_an_explicit_confirmation() {
    let insert = json!({
        "table": {"schema": "sales", "name": "Items"},
        "values": {"label": VALUE_MARKER},
    });
    let delete = json!({"table": {"schema": "sales", "name": "Items"}, "filters": {"id": 1}});
    // An explicit confirmation reaches the statement.
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start_inline("both", port, Yolo::Off, true);
    let round = input_required(&server.call_tool_with_meta("insert_row", insert.clone(), true));
    let id = server.begin_retry_with_meta(
        "insert_row",
        insert.clone(),
        &round.state,
        round.answer(json!({"action": "accept", "content": {"confirm": true}})),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "connection_failed",
        "a confirmed retry must reach SQL Server: {response}"
    );
    assert_eq!(
        server.audit_record("insert_row")["approval"],
        "granted",
        "the audit trail must record the granted approval"
    );

    // Everything else refuses, and none of it connects.
    for answer in [
        json!({"action": "accept", "content": {"confirm": false}}),
        json!({"action": "accept"}),
        json!({"action": "accept", "content": {}}),
        json!({"action": "accept", "content": {"confirm": "true"}}),
        json!({"action": "decline"}),
        json!({"action": "cancel"}),
    ] {
        let peer = CountingPeer::start();
        let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
        let round =
            input_required(&server.call_tool_with_meta("delete_rows", delete.clone(), true));
        let id = server.begin_retry_with_meta(
            "delete_rows",
            delete.clone(),
            &round.state,
            round.answer(answer.clone()),
        );
        let response = server.response(id);
        let result = &response["result"];
        let error = approval_error(result);
        assert_eq!(error["code"], "approval_denied", "{answer}: {response}");
        assert_eq!(
            error["mutation_outcome"], "not_attempted",
            "{answer}: {response}"
        );
        assert_eq!(error["retryable"], false, "{answer}: {response}");
        assert_eq!(error_text(result), error["message"], "{answer}: {response}");
        assert_eq!(
            server.audit_record("delete_rows")["approval"],
            "denied",
            "{answer}: the audit trail must record the refusal"
        );
        thread::sleep(CONNECTION_GRACE);
        assert_eq!(
            peer.attempts(),
            0,
            "{answer}: a refused mutation must not connect"
        );
    }

    // A response the round never asked for is not an approval either.
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let round = input_required(&server.call_tool_with_meta("delete_rows", delete.clone(), true));
    let mut responses = one_response(
        "elsewhere",
        json!({"action": "accept", "content": {"confirm": true}}),
    );
    responses[round.key.as_str()] = json!({"action": "accept", "content": {"confirm": true}});
    let id = server.begin_retry_with_meta("delete_rows", delete, &round.state, responses);
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "approval_denied",
        "an extra response is not this round's answer: {response}"
    );
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "nothing may connect");
}

/// A state is single use and only ever valid for the operation it was issued
/// for: a reused, forged or differently bound state refuses without running
/// anything.
#[test]
fn a_reused_forged_or_differently_bound_state_is_refused() {
    let arguments = json!({"table": {"name": "Items"}, "filters": {"id": 1}});
    let grant = json!({"action": "accept", "content": {"confirm": true}});

    // Reused: the first retry runs the statement, the second cannot.
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let id = server.begin_retry_with_meta(
        "delete_rows",
        arguments.clone(),
        &round.state,
        round.answer(grant.clone()),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "connection_failed",
        "the live state must authorize exactly this prepared operation: {response}"
    );
    let after_first = peer.attempts();
    let id = server.begin_retry_with_meta(
        "delete_rows",
        arguments.clone(),
        &round.state,
        round.answer(grant.clone()),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "approval_denied",
        "a consumed state must be refused: {response}"
    );
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        after_first,
        "a reused state must not reach SQL Server"
    );

    // Forged: a token this server never issued.
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let id = server.begin_retry_with_meta(
        "delete_rows",
        arguments.clone(),
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        one_response("approval", grant.clone()),
    );
    let response = server.response(id);
    let error = approval_error(&response["result"]);
    assert_eq!(error["code"], "approval_denied", "{response}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{response}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "a forged state must not connect");

    // Bound to another operation: other arguments, then another tool.
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let id = server.begin_retry_with_meta(
        "delete_rows",
        json!({"table": {"name": "Items"}, "filters": {"id": 2}}),
        &round.state,
        round.answer(grant.clone()),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "approval_denied",
        "a state replayed with other arguments must be refused: {response}"
    );
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "a mismatched state must not connect");

    // The refusal above ran nothing and did not answer the original question:
    // the prepared operation it was issued for is still answerable once.
    let id = server.begin_retry_with_meta(
        "delete_rows",
        arguments.clone(),
        &round.state,
        round.answer(grant.clone()),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "connection_failed",
        "the state still belongs to the operation that asked: {response}"
    );

    // ... but not to another tool.
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let id = server.begin_retry_with_meta(
        "update_rows",
        json!({
            "table": {"name": "Items"},
            "values": {"label": VALUE_MARKER},
            "filters": {"id": 1},
        }),
        &round.state,
        round.answer(grant.clone()),
    );
    let response = server.response(id);
    assert_eq!(
        approval_error(&response["result"])["code"],
        "approval_denied",
        "a state bound to one tool must not authorize another: {response}"
    );
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "a foreign tool must not connect");
}

/// A state with no answer is not an answer: the live round is consumed and the
/// call is refused without reaching SQL Server.
#[test]
fn a_retry_with_a_live_state_but_no_answer_is_refused() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let arguments = json!({"table": {"name": "Items"}, "filters": {"id": 1}});
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let id = server.begin_retry_without_responses("delete_rows", arguments, &round.state);
    let result = server.result(id);
    let error = approval_error(&result);
    assert_eq!(error["code"], "approval_denied", "{result}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{result}");
    assert_eq!(error["retryable"], false, "{result}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "a state without an answer must not connect"
    );
    let audit = server.audit_record("delete_rows");
    assert_eq!(audit["approval"], "denied", "{audit}");
    assert_eq!(audit["code"], "approval_denied", "{audit}");
}

/// Answers without a state name no prepared operation, so they authorize
/// nothing even when they would be a valid confirmation for a live round.
#[test]
fn an_answer_without_a_state_is_refused() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let arguments = json!({"table": {"name": "Items"}, "filters": {"id": 1}});
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let id = server.begin_retry_without_state(
        "delete_rows",
        arguments,
        round.answer(json!({"action": "accept", "content": {"confirm": true}})),
    );
    let result = server.result(id);
    let error = approval_error(&result);
    assert_eq!(error["code"], "approval_denied", "{result}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{result}");
    assert_eq!(error["retryable"], false, "{result}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        0,
        "an answer without a state must not connect"
    );
    let audit = server.audit_record("delete_rows");
    assert_eq!(audit["approval"], "denied", "{audit}");
    assert_eq!(audit["code"], "approval_denied", "{audit}");
}

/// Round fields belong to the `tools/call` envelope, never to the operation's
/// arguments: smuggling either one inside `arguments` is an invalid input, not
/// a shortcut past the gate.
#[test]
fn round_fields_smuggled_into_arguments_are_rejected() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let arguments = json!({"table": {"name": "Items"}, "filters": {"id": 1}});
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let answer = round.answer(json!({"action": "accept", "content": {"confirm": true}}));
    for smuggled in [
        json!({"requestState": round.state}),
        json!({"inputResponses": answer}),
        json!({"requestState": round.state, "inputResponses": answer}),
    ] {
        let mut nested = arguments.clone();
        for (key, value) in smuggled.as_object().expect("object fields") {
            nested[key] = value.clone();
        }
        let result = server.call_tool_with_meta("delete_rows", nested, true);
        let error = approval_error(&result);
        assert_eq!(error["code"], "invalid_arguments", "{smuggled}: {result}");
        assert_eq!(
            error["mutation_outcome"], "not_attempted",
            "{smuggled}: {result}"
        );
    }
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "smuggled fields must not connect");
    let audit = server.audit_record("delete_rows");
    assert_eq!(audit["code"], "invalid_arguments", "{audit}");
    assert_eq!(audit["status"], "error", "{audit}");
    assert!(
        audit.get("approval").is_none(),
        "an invalid call never reaches the gate: {audit}"
    );
}

/// Claiming a state is one atomic step: two retries of the same live round
/// cannot both be authorized, so at most one of them reaches SQL Server.
#[test]
fn two_concurrent_retries_of_one_state_connect_at_most_once() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let arguments = json!({"table": {"name": "Items"}, "filters": {"id": 1}});
    let round = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    let mut ids = Vec::new();
    for _ in 0..2 {
        ids.push(server.begin_retry_with_meta(
            "delete_rows",
            arguments.clone(),
            &round.state,
            round.answer(json!({"action": "accept", "content": {"confirm": true}})),
        ));
    }
    let mut codes = Vec::new();
    for result in server.results(&ids) {
        codes.push(
            approval_error(&result)["code"]
                .as_str()
                .unwrap_or_else(|| panic!("refusal without a code: {result}"))
                .to_owned(),
        );
    }
    codes.sort();
    assert_eq!(
        codes,
        ["approval_denied", "connection_failed"],
        "exactly one retry claims the state"
    );
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(
        peer.attempts(),
        1,
        "only the retry that claimed the state may connect"
    );
    let mut approvals = server
        .audit_records("delete_rows", 2)
        .iter()
        .map(|audit| audit["approval"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    approvals.sort();
    assert_eq!(approvals, ["denied", "granted"]);
}

/// The pending store is bounded: past the 64 live rounds it holds, a new
/// mutation is refused through the existing unavailable path and nothing
/// connects.
#[test]
fn the_pending_round_store_is_capped() {
    let peer = CountingPeer::start();
    let mut server = Server::start_inline("write", peer.port, Yolo::Off, true);
    let arguments = json!({"table": {"name": "Items"}, "filters": {"id": 1}});
    let first = input_required(&server.call_tool_with_meta("delete_rows", arguments.clone(), true));
    for round in 1..64 {
        let result = server.call_tool_with_meta("delete_rows", arguments.clone(), true);
        assert_eq!(
            result["resultType"], "input_required",
            "round {round} must be asked, not refused: {result}"
        );
    }
    let result = server.call_tool_with_meta("delete_rows", arguments.clone(), true);
    approval_unavailable(&result);
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "a capped round must not connect");
    let audit = server.audit_record("delete_rows");
    assert_eq!(audit["approval"], "unavailable", "{audit}");
    assert_eq!(audit["code"], "approval_unavailable", "{audit}");
    // A matched retry is terminal even when the client withdrew the capability.
    let refused = server.request_with_meta(
        "tools/call",
        json!({
            "name": "delete_rows", "arguments": arguments, "requestState": first.state,
            "inputResponses": first.answer(json!({"action":"cancel"})),
        }),
        false,
    );
    approval_unavailable(&refused["result"]);
    input_required(&server.call_tool_with_meta("delete_rows", arguments, true));
    assert_eq!(peer.attempts(), 0);
}

/// An `initialize`-era connection keeps today's push prompt: it is never handed
/// an `input_required` result, because rmcp refuses one that the peer did not
/// negotiate.
#[test]
fn a_legacy_client_keeps_the_push_prompt_and_never_sees_a_round() {
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start("both", port, Yolo::Off, true);
    let id = server.begin_tool_call(
        "update_rows",
        json!({
            "table": {"schema": "sales", "name": "Items"},
            "values": {"label": VALUE_MARKER},
            "filters": {"id": 7},
        }),
    );
    let request = server.await_elicitation();
    assert!(
        request["params"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("update_rows")),
        "the legacy prompt must still name the tool: {request}"
    );
    server.answer(
        &request,
        json!({"action": "accept", "content": {"confirm": true}}),
    );
    let response = server.response(id);
    let result = &response["result"];
    assert!(
        result.get("resultType").is_none(),
        "a legacy peer gets an ordinary tool result, never a round: {response}"
    );
    assert_eq!(
        approval_error(result)["code"],
        "connection_failed",
        "the legacy answer must still be honoured: {response}"
    );
    assert_eq!(server.audit_record("update_rows")["approval"], "granted");
}

/// A call that echoes a state is always validated as a retry. A legacy
/// connection has no round to validate, so the state is refused instead of
/// silently re-asking the human.
#[test]
fn a_legacy_client_that_echoes_an_unknown_state_is_refused_instead_of_prompted() {
    let peer = CountingPeer::start();
    let mut server = Server::start("write", peer.port, Yolo::Off, true);
    let id = server.begin_retry(
        "delete_rows",
        json!({"table": {"name": "Items"}, "filters": {"id": 1}}),
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        one_response(
            "approval",
            json!({"action": "accept", "content": {"confirm": true}}),
        ),
    );
    let response = server.response(id);
    let error = approval_error(&response["result"]);
    assert_eq!(error["code"], "approval_denied", "{response}");
    assert_eq!(error["mutation_outcome"], "not_attempted", "{response}");
    thread::sleep(CONNECTION_GRACE);
    assert_eq!(peer.attempts(), 0, "an unknown state must not connect");
}

/// The bypass stays a bypass for a modern client: no round, no prompt, and the
/// statement reaches the database.
#[test]
fn yolo_still_bypasses_the_gate_for_a_modern_client() {
    let (port, _peer) = support::dropping_peer();
    let mut server = Server::start_inline("write", port, Yolo::Flag, true);
    let result = server.call_tool_with_meta(
        "insert_row",
        json!({"table": {"name": "Items"}, "values": {"id": 1}}),
        true,
    );
    assert_ne!(
        result["resultType"], "input_required",
        "a bypassed gate asks nothing: {result}"
    );
    assert_eq!(
        approval_error(&result)["code"],
        "connection_failed",
        "--yolo must reach the database layer: {result}"
    );
    assert_eq!(
        server.audit_record("insert_row")["approval"],
        "yolo",
        "the bypass must be audited"
    );
}
