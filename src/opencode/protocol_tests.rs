use std::fs;
use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::*;
use crate::agent::{AgentKind, ReviewProfile};
use crate::paths::ArtifactPaths;
use crate::run_log::RunLog;
use crate::session::{DEFAULT_QUESTION_ANSWER, Phase, run_plan_build_phase};

struct Request {
    method: String,
    path: String,
    query: String,
    auth: String,
    body: Value,
}

enum Reply {
    Json(Value),
    Empty(&'static str),
    Events(mpsc::UnboundedReceiver<Value>),
}

struct Fixture {
    address: SocketAddr,
    listener: JoinHandle<()>,
}

impl Fixture {
    async fn start(mut route: impl FnMut(Request) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let listener = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (socket, request) = read_request(socket).await;
                let reply = route(request);
                tokio::spawn(write_reply(socket, reply));
            }
        });
        Self { address, listener }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

async fn read_request(mut socket: TcpStream) -> (TcpStream, Request) {
    let mut reader = BufReader::new(&mut socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let url = parts.next().unwrap();
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let path = path.to_string();
    let query = query.to_string();
    let mut auth = String::new();
    let mut length = 0;
    loop {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        if line.trim_end().is_empty() {
            break;
        }
        let (key, value) = line.split_once(':').unwrap();
        if key.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
        if key.eq_ignore_ascii_case("authorization") {
            auth = value.trim().to_string();
        }
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (
        socket,
        Request {
            method,
            path,
            query,
            auth,
            body,
        },
    )
}

async fn write_reply(mut socket: TcpStream, reply: Reply) {
    let (status, content_type, body) = match reply {
        Reply::Json(body) => ("200 OK", "application/json", body.to_string()),
        Reply::Empty(status) => (status, "text/plain", String::new()),
        Reply::Events(mut events) => {
            let result = socket.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\n\r\n",
            ).await;
            if result.is_err() {
                return;
            }
            while let Some(event) = events.recv().await {
                if socket
                    .write_all(format!("data: {event}\n\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
            return;
        }
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len(),
    );
    let _ = socket.write_all(format!("{header}{body}").as_bytes()).await;
}

const FIXTURE_CLI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/opencode-server.sh"
);

fn open_stream(live: &mut Option<mpsc::UnboundedSender<Value>>, connected: Value) -> Reply {
    let (send, receive) = mpsc::unbounded_channel();
    send.send(connected).unwrap();
    *live = Some(send);
    Reply::Events(receive)
}

fn v1_event(kind: &str, data: Value) -> Value {
    json!({ "type": kind, "properties": data })
}

#[tokio::test]
async fn legacy_sdk_uses_one_session_for_plan_and_build() {
    let dir = tempfile::tempdir().unwrap();
    let artifacts = ArtifactPaths::with_timestamp(dir.path(), AgentKind::OpenCode, "go", "test");
    let run_log = RunLog::open(&artifacts).unwrap();
    let mut live = None;
    let mut planned = false;
    let denied = format!("{}/DEPTH.md", artifacts.rel_prefix);
    let fixture = Fixture::start(move |request| {
        let send = |events: &Option<mpsc::UnboundedSender<Value>>, event| {
            events.as_ref().unwrap().send(event).unwrap();
        };
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/session") => Reply::Json(json!({ "id": "legacy", "slug": "fixture" })),
            ("GET", "/event") => open_stream(&mut live, v1_event("server.connected", json!({}))),
            ("POST", "/session/legacy/prompt_async") => {
                assert_eq!(request.body["model"]["providerID"], "opencode-go");
                assert_eq!(request.body["model"]["modelID"], "go");
                if !planned {
                    assert_eq!(request.body["agent"], "plan");
                    send(&live, v1_event("permission.asked", json!({
                        "sessionID": "legacy", "id": "edit", "permission": "edit", "patterns": [denied],
                    })));
                } else {
                    assert_eq!(request.body["agent"], "build");
                    send(&live, v1_event("session.idle", json!({ "sessionID": "legacy" })));
                }
                Reply::Empty("204 No Content")
            }
            ("POST", "/permission/edit/reply") => {
                assert_eq!(request.body["reply"], "reject");
                send(&live, v1_event("question.asked", json!({
                    "sessionID": "legacy", "id": "choice", "questions": [{
                        "header": "Approach", "question": "Which?", "options": [
                            {"label": "First", "description": ""}, {"label": "Second", "description": ""}
                        ]
                    }]
                })));
                Reply::Json(json!(true))
            }
            ("POST", "/question/choice/reply") => {
                assert_eq!(request.body, json!({ "answers": [["First"]] }));
                planned = true;
                send(&live, v1_event("session.idle", json!({ "sessionID": "legacy" })));
                Reply::Json(json!(true))
            }
            ("GET", "/permission" | "/question") => Reply::Json(json!([])),
            ("GET", "/session/status") => Reply::Json(json!({ "legacy": { "type": "busy" } })),
            _ => panic!("unexpected legacy request {} {}", request.method, request.path),
        }
    }).await;
    let server = ManagedServer::start(
        ServerOptions::new()
            .directory(dir.path())
            .port(fixture.address.port())
            .binary(FIXTURE_CLI),
    )
    .await
    .unwrap();
    let client = build_client(server.url(), dir.path()).unwrap();
    let runtime = OpenCodeRuntime::V1 { server, client };
    let result = timeout(
        Duration::from_secs(10),
        run_plan_build_phase(
            &runtime,
            Phase {
                name: "depth",
                profile: ReviewProfile::Repository,
                artifacts: &artifacts,
                run_log: &run_log,
            },
            "plan",
            "build",
            &opencode_go_model("go"),
            &[],
        ),
    )
    .await;
    stop_runtime(runtime).await.unwrap();

    assert_eq!(result.unwrap().unwrap(), "legacy");
    let audit = fs::read_to_string(run_log.path()).unwrap();
    assert!(audit.contains("kind=question"));
    assert_eq!(audit.lines().count(), 1);
}

const SESSION: &str = "test-session";

fn durable(kind: &str, seq: u64, data: Value) -> Value {
    json!({ "type": kind, "durable": { "aggregateID": SESSION, "seq": seq }, "data": data })
}

struct NativeFixture {
    target: std::path::PathBuf,
    report: std::path::PathBuf,
    report_resource: String,
    live: Option<mpsc::UnboundedSender<Value>>,
    pending: Vec<Value>,
    pending_form: bool,
    selected_build: bool,
    prompt_count: u64,
    terminal: Option<&'static str>,
    projected: Option<Value>,
}

impl NativeFixture {
    fn route(&mut self, request: Request) -> Reply {
        let password = fs::read_to_string(self.target.join("lease-password")).unwrap();
        let authenticated = reqwest::Client::new()
            .get("http://127.0.0.1")
            .basic_auth("opencode", Some(password))
            .build()
            .unwrap();
        assert_eq!(
            request.auth,
            authenticated.headers()[reqwest::header::AUTHORIZATION]
        );

        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/session") => {
                assert_eq!(request.body["title"], "middleton: depth");
                assert_eq!(request.body["agent"], "plan");
                assert_eq!(
                    request.body["model"],
                    json!({ "providerID": "opencode-go", "id": "go" })
                );
                assert_eq!(
                    request.body["location"]["directory"],
                    json!(self.target.canonicalize().unwrap())
                );
                assert_eq!(request.body["permissions"][0]["effect"], "ask");
                Reply::Json(json!({ "data": { "id": SESSION } }))
            }
            ("GET", "/api/event") => open_stream(
                &mut self.live,
                json!({ "type": "server.connected", "data": {} }),
            ),
            ("GET", "/api/session/test-session/message") => {
                assert!(request.query.contains("type=idle"));
                Reply::Json(json!({ "data": self.projected.iter().collect::<Vec<_>>() }))
            }
            ("POST", "/api/session/test-session/agent") => {
                assert!(!self.selected_build);
                assert_eq!(self.prompt_count, 1);
                assert!(!self.pending_form);
                assert_eq!(request.body, json!({ "agent": "build" }));
                self.selected_build = true;
                Reply::Empty("204 No Content")
            }
            ("POST", "/api/session/test-session/prompt") => self.prompt(request.body),
            ("GET", "/api/experimental/session/test-session/log") => self.replay(&request.query),
            ("GET", "/api/session/test-session/permission") => {
                Reply::Json(json!({ "data": self.pending }))
            }
            ("POST", "/api/session/test-session/permission/plan-edit/reply") => {
                self.permission_reply("plan-edit", "reject", request.body)
            }
            ("POST", "/api/session/test-session/permission/build-edit/reply") => {
                self.permission_reply("build-edit", "once", request.body)
            }
            ("POST", "/api/session/test-session/permission/outside/reply") => {
                self.permission_reply("outside", "reject", request.body)
            }
            ("POST", "/api/session/test-session/permission/settled/reply") => {
                self.permission_reply("settled", "once", request.body);
                Reply::Empty("404 Not Found")
            }
            ("GET", "/api/session/test-session/form") if self.pending_form => {
                Reply::Json(json!({ "data": [{
                    "id": "questions", "sessionID": SESSION, "title": "Questions", "metadata": { "kind": "question" },
                    "fields": [
                        {"key": "q0", "type": "string", "options": [{"value": "first", "label": "First label"}, {"value": "second"}]},
                        {"key": "q1", "type": "string", "options": []},
                        {"key": "q2", "type": "multiselect", "options": [{"value": "multi"}]}
                    ]
                }]}))
            }
            ("GET", "/api/session/test-session/form") => Reply::Json(json!({ "data": [] })),
            ("POST", "/api/session/test-session/form/questions/reply") => {
                assert_eq!(
                    request.body,
                    json!({ "answer": {
                        "q0": "first", "q1": DEFAULT_QUESTION_ANSWER, "q2": ["multi"]
                    }})
                );
                self.pending_form = false;
                self.emit(
                    "session.execution.succeeded",
                    5,
                    json!({ "sessionID": SESSION }),
                );
                Reply::Empty("204 No Content")
            }
            _ => panic!(
                "unexpected native request {} {}",
                request.method, request.path
            ),
        }
    }

    fn emit(&self, kind: &str, seq: u64, data: Value) {
        self.live
            .as_ref()
            .unwrap()
            .send(durable(kind, seq, data))
            .unwrap();
    }

    fn prompt(&mut self, body: Value) -> Reply {
        self.prompt_count += 1;
        let id = format!("prompt-{}", self.prompt_count);
        let inbox = json!({ "sessionID": SESSION, "inboxID": id });
        let session = json!({ "sessionID": SESSION });
        match self.prompt_count {
            1 => {
                assert_eq!(body["text"], "plan");
                self.emit("session.execution.succeeded", 1, session);
                self.emit("session.inbox.enqueued", 2, inbox);
                self.live.take();
            }
            2 => {
                assert!(self.selected_build);
                assert_eq!(body["text"], "build");
                self.emit("session.execution.succeeded", 5, session.clone());
                self.emit("session.inbox.enqueued", 6, inbox.clone());
                self.emit("session.execution.started", 7, session);
                self.emit("session.inbox.delivered", 8, inbox);
                let allowed = self.permission("build-edit", &self.report_resource);
                self.live
                    .as_ref()
                    .unwrap()
                    .send(json!({ "type": "permission.asked", "data": allowed }))
                    .unwrap();
                self.pending = vec![
                    allowed,
                    self.permission("outside", "README.md"),
                    self.permission("settled", &self.report_resource),
                ];
            }
            3 => {
                assert!(body["text"].as_str().unwrap().contains("still missing"));
                fs::write(&self.report, "# Depth\n").unwrap();
                self.emit("session.inbox.enqueued", 10, inbox.clone());
                self.emit("session.execution.started", 11, session.clone());
                self.emit("session.inbox.delivered", 12, inbox);
                self.emit("session.execution.succeeded", 13, session);
            }
            _ => panic!("unexpected prompt attempt"),
        }
        Reply::Json(json!({ "data": { "id": id } }))
    }

    fn replay(&mut self, query: &str) -> Reply {
        assert!(query.contains("follow=true"));
        assert!(query.contains("after=2"));
        let stream = open_stream(
            &mut self.live,
            durable(
                "session.execution.succeeded",
                1,
                json!({ "sessionID": SESSION }),
            ),
        );
        self.emit(
            "session.execution.started",
            3,
            json!({ "sessionID": SESSION }),
        );
        if self.terminal == Some("transcript.interrupted") {
            self.live
                .as_ref()
                .unwrap()
                .send(json!({
                    "type": "log.synced", "aggregateID": SESSION, "seq": 4,
                }))
                .unwrap();
            self.projected = Some(json!({ "id": "new-idle", "outcome": "interrupted" }));
        } else if let Some(terminal) = self.terminal {
            self.emit(terminal, 4, json!({ "sessionID": SESSION, "reason": "user", "error": { "message": "model unavailable" }}));
        } else {
            self.emit(
                "session.inbox.delivered",
                4,
                json!({ "sessionID": SESSION, "inboxID": "prompt-1" }),
            );
            self.pending = vec![self.permission("plan-edit", &self.report_resource)];
            self.pending_form = true;
        }
        stream
    }

    fn permission(&self, id: &str, resource: &str) -> Value {
        json!({ "id": id, "sessionID": SESSION, "action": "edit", "resources": [resource] })
    }

    fn permission_reply(&mut self, id: &str, decision: &str, body: Value) -> Reply {
        assert_eq!(body, json!({ "decision": decision }));
        let before = self.pending.len();
        self.pending.retain(|permission| permission["id"] != id);
        assert_eq!(self.pending.len() + 1, before);
        if self.selected_build && self.pending.is_empty() {
            self.emit(
                "session.execution.succeeded",
                9,
                json!({ "sessionID": SESSION }),
            );
        }
        Reply::Empty("204 No Content")
    }
}

async fn run_native_fixture(terminal: Option<&'static str>) -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let artifacts = ArtifactPaths::with_timestamp(dir.path(), AgentKind::OpenCode, "go", "test");
    let run_log = RunLog::open(&artifacts).unwrap();
    let report = artifacts.join("DEPTH.md");
    let mut state = NativeFixture {
        target: dir.path().to_path_buf(),
        report: report.clone(),
        report_resource: artifacts.rel("DEPTH.md"),
        live: None,
        pending: Vec::new(),
        pending_form: false,
        selected_build: false,
        prompt_count: 0,
        terminal,
        projected: None,
    };
    let fixture = Fixture::start(move |request| state.route(request)).await;
    fs::write(
        dir.path().join("fixture-address"),
        format!("{}\n", fixture.address),
    )
    .unwrap();
    let runtime = start_runtime(dir.path(), "127.0.0.1", FIXTURE_CLI)
        .await
        .unwrap();
    let result = timeout(
        Duration::from_secs(50),
        run_plan_build_phase(
            &runtime,
            Phase {
                name: "depth",
                profile: ReviewProfile::Documents,
                artifacts: &artifacts,
                run_log: &run_log,
            },
            "plan",
            "build",
            &opencode_go_model("go"),
            &[report.as_path()],
        ),
    )
    .await
    .unwrap();
    stop_runtime(runtime).await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("lease-closed")).unwrap(),
        "closed\n"
    );
    let audit = fs::read_to_string(run_log.path()).unwrap();
    if terminal.is_none() {
        assert_eq!(fs::read_to_string(report).unwrap(), "# Depth\n");
        assert!(audit.contains("step=plan kind=question"));
        assert!(audit.contains("step=build kind=permission"));
        assert_eq!(audit.lines().count(), 2);
    } else {
        assert!(audit.is_empty());
    }
    result.map(|id| assert_eq!(id, SESSION))
}

#[tokio::test]
async fn native_phase_replays_events_polls_interactions_and_retries_reports() {
    run_native_fixture(None).await.unwrap();
}

#[tokio::test]
async fn native_phase_propagates_failed_and_interrupted_turns() {
    for (terminal, expected) in [
        ("session.execution.failed", "model unavailable"),
        ("session.execution.interrupted", "interrupted: user"),
        ("transcript.interrupted", "OpenCode turn interrupted"),
    ] {
        let error = run_native_fixture(Some(terminal)).await.unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
}
