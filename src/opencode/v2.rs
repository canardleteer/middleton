use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use opencode_rs::types::project::ModelRef;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{debug, warn};
use url::Url;
use uuid::Uuid;

use crate::agent::opencode_permission_reply;
use crate::paths::ArtifactPaths;
use crate::session::{
    DEFAULT_QUESTION_ANSWER, INACTIVITY_TIMEOUT, Phase, SESSION_DEADLINE, SessionStep,
    is_read_permission, is_write_permission,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Server {
    child: Child,
    http: Client,
    url: Url,
    password: String,
}

impl Server {
    pub(crate) async fn start(target: &Path, hostname: &str, binary: &str) -> Result<Self> {
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(REQUEST_TIMEOUT)
            .build()
            .context("build OpenCode 2.x HTTP client")?;
        let password = Uuid::new_v4().simple().to_string();
        let user_config = std::env::var_os("OPENCODE_CONFIG_CONTENT").unwrap_or_default();
        let user_config = user_config
            .to_str()
            .context("OpenCode inline config is not UTF-8")?;
        let config = permission_config(user_config)?;
        let mut child = Command::new(binary)
            .args(["serve", "--stdio", "--port", "0", "--hostname", hostname])
            .current_dir(target)
            .env("OPENCODE_PASSWORD", &password)
            .env("OPENCODE_CONFIG_CONTENT", config)
            .env_remove("OPENCODE_SERVER_PASSWORD")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("spawn OpenCode 2.x stdio server")?;

        let stdout = child
            .stdout
            .take()
            .context("capture OpenCode server stdout")?;
        let mut stdout = BufReader::new(stdout);
        let startup = timeout(REQUEST_TIMEOUT, read_startup_url(&mut stdout))
            .await
            .context("timed out waiting for OpenCode server URL")
            .and_then(|result| result);
        let url = match startup {
            Ok(url) => url,
            Err(error) => {
                if let Err(shutdown) = child.kill().await {
                    warn!(%shutdown, "stop OpenCode server after startup failed");
                }
                return Err(error);
            }
        };
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
        });

        Ok(Self {
            child,
            http,
            url,
            password,
        })
    }

    pub(crate) async fn stop(self) -> Result<()> {
        let Self { mut child, .. } = self;
        // The stdio server leases its listener for the lifetime of stdin.
        drop(child.stdin.take());
        match timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
            Ok(status) => {
                let status = status.context("reap OpenCode 2.x server")?;
                ensure!(status.success(), "OpenCode 2.x server exited with {status}");
                Ok(())
            }
            Err(_) => {
                child
                    .kill()
                    .await
                    .context("kill OpenCode 2.x server after shutdown timeout")?;
                bail!("OpenCode 2.x server did not shut down after stdin closed");
            }
        }
    }

    fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .expect("OpenCode server URL has an HTTP origin")
            .pop_if_empty()
            .extend(path);
        self.http
            .request(method, url)
            .basic_auth("opencode", Some(&self.password))
    }

    pub(crate) async fn create_session(
        &self,
        target: &Path,
        title: &str,
        model: &ModelRef,
    ) -> Result<Session<'_>> {
        let directory = target
            .canonicalize()
            .context("resolve OpenCode session directory")?;
        let provider = model
            .provider_id
            .as_deref()
            .context("OpenCode model has no provider")?;
        let model_id = model
            .model_id
            .as_deref()
            .context("OpenCode model has no ID")?;
        let request = self
            .request(Method::POST, &["api", "session"])
            .json(&json!({
                "title": title,
                "location": { "directory": directory },
                "agent": "plan",
                "model": { "providerID": provider, "id": model_id },
                // Ask for tools regardless of the selected agent's defaults.
                "permissions": [{ "action": "*", "resource": "*", "effect": "ask" }],
            }));
        let session: Id = response_data(request)
            .await
            .context("create OpenCode 2.x session")?;
        Ok(Session {
            server: self,
            id: session.id,
            step: SessionStep::Plan,
            sequence: None,
        })
    }

    async fn live_events(&self) -> Result<EventStream> {
        let mut stream = open_events(self.request(Method::GET, &["api", "event"])).await?;
        let connected = timeout(REQUEST_TIMEOUT, stream.next())
            .await
            .context("wait for OpenCode event stream")?
            .context("OpenCode event stream closed before connecting")??;
        ensure!(
            connected.kind == "server.connected",
            "OpenCode event stream did not confirm connection"
        );
        Ok(stream)
    }
}

fn permission_config(content: &str) -> Result<String> {
    let mut config: Map<String, Value> = if content.trim().is_empty() {
        Map::new()
    } else {
        jsonc_parser::parse_to_serde_value(content, &Default::default())
            .map_err(|_| anyhow::anyhow!("parse OPENCODE_CONFIG_CONTENT as a JSONC object"))?
    };
    let policies = config
        .entry("policies")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("OpenCode inline config policies must be an array")?;
    // In v2 a saved grant can settle even an explicit session-level ask.
    // Managed policy can require a reply while leaving saved grants in place.
    policies.push(json!({
        "action": "experimental.tool.auto", "resource": "*", "effect": "deny",
    }));
    Ok(serde_json::to_string(&config)?)
}

#[derive(Deserialize)]
struct StartupUrl {
    url: String,
}

async fn read_startup_url(stdout: &mut BufReader<tokio::process::ChildStdout>) -> Result<Url> {
    let mut lines = stdout.lines();
    while let Some(line) = lines
        .next_line()
        .await
        .context("read OpenCode stdio startup")?
    {
        if let Ok(StartupUrl { url }) = serde_json::from_str::<StartupUrl>(&line) {
            let url = Url::parse(&url).context("parse OpenCode stdio server URL")?;
            ensure!(
                url.scheme() == "http"
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "invalid OpenCode stdio server URL"
            );
            return Ok(url);
        }
    }
    bail!("OpenCode server exited before announcing its URL")
}

pub(crate) struct Session<'a> {
    server: &'a Server,
    id: String,
    step: SessionStep,
    sequence: Option<u64>,
}

impl Session<'_> {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) async fn run_step(
        &mut self,
        prompt: &str,
        step: SessionStep,
        phase: &Phase<'_>,
    ) -> Result<()> {
        if step != self.step {
            send(
                self.server
                    .request(Method::POST, &["api", "session", self.id(), "agent"])
                    .json(&json!({ "agent": step.agent() })),
            )
            .await
            .context("switch OpenCode session agent")?;
            self.step = step;
        }

        let previous_terminal = self.latest_terminal().await?.map(|message| message.id);
        let events = match self.server.live_events().await {
            Ok(events) => Some(events),
            Err(error) => {
                warn!(session_id = self.id, %error, "OpenCode live stream unavailable; using session log");
                None
            }
        };
        let request = self
            .server
            .request(Method::POST, &["api", "session", self.id(), "prompt"])
            .json(&json!({ "text": prompt }));
        let queued: Id = response_data(request)
            .await
            .context("queue OpenCode prompt")?;

        timeout(
            SESSION_DEADLINE,
            self.wait_for_turn(Turn::new(queued.id, previous_terminal), events, phase),
        )
        .await
        .with_context(|| format!("session {} timed out after 1 hour", self.id))?
    }

    async fn wait_for_turn(
        &mut self,
        mut turn: Turn,
        mut events: Option<EventStream>,
        phase: &Phase<'_>,
    ) -> Result<()> {
        let mut last_activity = Instant::now();
        let mut check_transcript = false;
        let mut poll = interval(Duration::from_secs(1));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if last_activity.elapsed() >= INACTIVITY_TIMEOUT {
                bail!(
                    "session {} timed out after 5 minutes without activity",
                    self.id
                );
            }

            tokio::select! {
                event = async { events.as_mut().unwrap().next().await }, if events.is_some() => {
                    match event {
                        Some(Ok(event)) if event.kind == "log.synced" => {
                            // The stdio server can advance the cursor without retaining event rows.
                            // The transcript still records terminal outcomes for completed runs.
                            check_transcript = true;
                        }
                        Some(Ok(event)) => {
                            if let Some(position) = &event.durable
                                && position.aggregate_id == self.id
                                && self.sequence.is_none_or(|sequence| position.seq > sequence)
                            {
                                self.sequence = Some(position.seq);
                                last_activity = Instant::now();
                                if turn.observe(&event)? {
                                    return Ok(());
                                }
                            } else if self.handle_live_interaction(event, &mut turn, phase).await? {
                                last_activity = Instant::now();
                            }
                        }
                        failure => {
                            let reason = failure.and_then(Result::err);
                            warn!(session_id = self.id, ?reason, "OpenCode event stream disconnected; replaying session log");
                            events = None;
                        }
                    }
                }
                _ = poll.tick() => {
                    if events.is_none() {
                        match self.replay_events().await {
                            Ok(replay) => events = Some(replay),
                            Err(error) => {
                                debug!(session_id = self.id, %error, "could not reopen OpenCode session log");
                                check_transcript = true;
                            }
                        }
                    }
                    if self.poll_interactions(&mut turn, phase).await? {
                        last_activity = Instant::now();
                    }
                    if check_transcript && self.check_terminal_message(&turn).await? {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn latest_terminal(&self) -> Result<Option<TerminalMessage>> {
        let request = self
            .server
            .request(Method::GET, &["api", "session", self.id(), "message"])
            .query(&[("type", "idle"), ("order", "desc"), ("limit", "1")]);
        let messages: Vec<TerminalMessage> = response_data(request)
            .await
            .context("read OpenCode terminal messages")?;
        Ok(messages.into_iter().next())
    }

    async fn check_terminal_message(&self, turn: &Turn) -> Result<bool> {
        let Some(message) = self.latest_terminal().await? else {
            return Ok(false);
        };
        if turn.previous_terminal.as_deref() == Some(&message.id) {
            return Ok(false);
        }
        match message.outcome {
            Outcome::Succeeded if turn.delivered => Ok(true),
            Outcome::Succeeded => {
                let request = self.server.request(
                    Method::GET,
                    &["api", "session", self.id(), "message", &turn.id],
                );
                let response = request
                    .timeout(REQUEST_TIMEOUT)
                    .send()
                    .await
                    .context("find delivered OpenCode prompt")?;
                if response.status() == StatusCode::NOT_FOUND {
                    return Ok(false);
                }
                let message = check_status(response)?
                    .json::<Envelope<Value>>()
                    .await?
                    .data;
                Ok(message["type"] == "user")
            }
            Outcome::Failed => {
                let message = message
                    .error
                    .map(|error| error.message)
                    .unwrap_or_else(|| "unknown session error".to_string());
                bail!("OpenCode turn failed: {message}")
            }
            Outcome::Interrupted => bail!("OpenCode turn interrupted"),
        }
    }

    async fn replay_events(&self) -> Result<EventStream> {
        let mut request = self
            .server
            .request(
                Method::GET,
                &["api", "experimental", "session", self.id(), "log"],
            )
            .query(&[("follow", "true")]);
        if let Some(sequence) = self.sequence {
            request = request.query(&[("after", sequence)]);
        }
        open_events(request).await
    }

    async fn handle_live_interaction(
        &self,
        event: WireEvent,
        turn: &mut Turn,
        phase: &Phase<'_>,
    ) -> Result<bool> {
        match event.kind.as_str() {
            "permission.asked" => {
                let permission = serde_json::from_value(event.data)
                    .context("decode OpenCode permission event")?;
                self.reply_permission(permission, turn, phase).await
            }
            "form.created" => {
                let created: FormCreated =
                    serde_json::from_value(event.data).context("decode OpenCode form event")?;
                self.reply_form(created.form, turn, phase).await
            }
            _ => Ok(false),
        }
    }

    async fn poll_interactions(&self, turn: &mut Turn, phase: &Phase<'_>) -> Result<bool> {
        let mut activity = false;
        for permission in self.pending("permission").await {
            activity |= self.reply_permission(permission, turn, phase).await?;
        }
        for form in self.pending("form").await {
            activity |= self.reply_form(form, turn, phase).await?;
        }
        Ok(activity)
    }

    async fn pending<T: DeserializeOwned>(&self, kind: &str) -> Vec<T> {
        let request = self
            .server
            .request(Method::GET, &["api", "session", self.id(), kind]);
        response_data(request).await.unwrap_or_else(|error| {
            debug!(session_id = self.id, kind, %error, "could not poll pending OpenCode requests");
            Vec::new()
        })
    }

    async fn reply_permission(
        &self,
        request: Permission,
        turn: &mut Turn,
        phase: &Phase<'_>,
    ) -> Result<bool> {
        if request.session_id != self.id || !turn.settled.insert(request.id.clone()) {
            return Ok(false);
        }

        let action = request.action.to_ascii_lowercase();
        let permission = if action == "shell" {
            "bash"
        } else {
            action.as_str()
        };
        let allow = action == "question"
            || opencode_permission_reply(
                phase.profile,
                permission,
                self.step == SessionStep::Plan,
                is_write_permission(permission)
                    && writes_run_dir(&request.resources, phase.artifacts),
                is_read_permission(permission) || matches!(permission, "glob" | "grep"),
                is_write_permission(permission),
            );
        let decision = if allow { "once" } else { "reject" };
        let reply = self
            .server
            .request(
                Method::POST,
                &[
                    "api",
                    "session",
                    self.id(),
                    "permission",
                    &request.id,
                    "reply",
                ],
            )
            .json(&json!({ "decision": decision }));
        let acknowledged = acknowledge(reply)
            .await
            .with_context(|| format!("reply to OpenCode permission {}", request.id))?;

        if allow && acknowledged {
            phase.record_confirmed(
                self.step.agent(),
                "permission",
                format!(
                    "{} resources=[{}]",
                    request.action,
                    request.resources.join(", ")
                ),
            )?;
        }
        Ok(acknowledged)
    }

    async fn reply_form(&self, form: Form, turn: &mut Turn, phase: &Phase<'_>) -> Result<bool> {
        if form.session_id != self.id
            || form.metadata["kind"] != "question"
            || !turn.settled.insert(form.id.clone())
        {
            return Ok(false);
        }
        let mut answer = BTreeMap::new();
        for field in &form.fields {
            let value = field
                .options
                .first()
                .map_or(DEFAULT_QUESTION_ANSWER, |option| &option.value);
            let value = match field.kind.as_str() {
                "string" => json!(value),
                "multiselect" => json!([value]),
                kind => bail!("unsupported OpenCode question field type {kind}"),
            };
            answer.insert(&field.key, value);
        }
        let reply = self
            .server
            .request(
                Method::POST,
                &["api", "session", self.id(), "form", &form.id, "reply"],
            )
            .json(&json!({ "answer": answer }));
        let acknowledged = acknowledge(reply)
            .await
            .with_context(|| format!("answer OpenCode question form {}", form.id))?;
        if acknowledged {
            phase.record_confirmed(
                self.step.agent(),
                "question",
                format!("form_id={}", form.id),
            )?;
        }
        Ok(acknowledged)
    }
}

fn writes_run_dir(resources: &[String], artifacts: &ArtifactPaths) -> bool {
    let Ok(target) = artifacts.target.canonicalize() else {
        return false;
    };
    let Ok(run_dir) = artifacts.dir.canonicalize() else {
        return false;
    };
    if run_dir != target.join(&artifacts.rel_prefix) {
        return false;
    }
    !resources.is_empty()
        && resources.iter().all(|resource| {
            let path = Path::new(resource);
            if path.components().any(|part| part == Component::ParentDir) {
                return false;
            }
            let candidate = target.join(path);
            if !candidate.starts_with(&run_dir) {
                return false;
            }
            // Resolve the nearest existing ancestor so new files are allowed but symlinks
            // leading outside the run directory are rejected.
            for ancestor in candidate.ancestors() {
                match ancestor.symlink_metadata() {
                    Ok(_) => {
                        return ancestor
                            .canonicalize()
                            .is_ok_and(|path| path.starts_with(&run_dir));
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(_) => return false,
                }
            }
            false
        })
}

struct Turn {
    id: String,
    previous_terminal: Option<String>,
    queued: bool,
    started: bool,
    delivered: bool,
    settled: HashSet<String>,
}

impl Turn {
    fn new(id: String, previous_terminal: Option<String>) -> Self {
        Self {
            id,
            previous_terminal,
            queued: false,
            started: false,
            delivered: false,
            settled: HashSet::new(),
        }
    }

    fn observe(&mut self, event: &WireEvent) -> Result<bool> {
        let current_prompt = event.data["inboxID"].as_str() == Some(self.id.as_str());
        match event.kind.as_str() {
            "session.inbox.enqueued" if current_prompt => self.queued = true,
            "session.inbox.delivered" if current_prompt => self.delivered = true,
            "session.inbox.cancelled" if current_prompt => {
                bail!("OpenCode prompt {} was cancelled", self.id)
            }
            "session.execution.started" if self.queued => self.started = true,
            "session.execution.succeeded" if self.delivered => return Ok(true),
            // The server can fail a run before it reaches inbox delivery.
            "session.execution.failed" if self.started || self.delivered => {
                let message = event.data["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown session error");
                bail!("OpenCode turn failed: {message}");
            }
            "session.execution.interrupted" if self.started || self.delivered => {
                let reason = event.data["reason"].as_str().unwrap_or("unknown reason");
                bail!("OpenCode turn interrupted: {reason}");
            }
            _ => {}
        }
        Ok(false)
    }
}

#[derive(Deserialize)]
struct TerminalMessage {
    id: String,
    outcome: Outcome,
    error: Option<TerminalError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Succeeded,
    Failed,
    Interrupted,
}

#[derive(Deserialize)]
struct TerminalError {
    message: String,
}

#[derive(Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    data: Value,
    durable: Option<Durable>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Durable {
    #[serde(rename = "aggregateID")]
    aggregate_id: String,
    seq: u64,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct Permission {
    id: String,
    #[serde(rename = "sessionID")]
    session_id: String,
    action: String,
    resources: Vec<String>,
}

#[derive(Deserialize)]
struct FormCreated {
    form: Form,
}

#[derive(Deserialize)]
struct Form {
    id: String,
    #[serde(rename = "sessionID")]
    session_id: String,
    #[serde(default)]
    metadata: Value,
    fields: Vec<QuestionField>,
}

#[derive(Deserialize)]
struct QuestionField {
    key: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    options: Vec<QuestionOption>,
}

#[derive(Deserialize)]
struct QuestionOption {
    value: String,
}

type EventStream = Pin<Box<dyn Stream<Item = Result<WireEvent>> + Send>>;

async fn open_events(request: RequestBuilder) -> Result<EventStream> {
    let response = timeout(
        REQUEST_TIMEOUT,
        request.header(header::ACCEPT, "text/event-stream").send(),
    )
    .await
    .context("open OpenCode event stream")??;
    let response = check_status(response)?;
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    ensure!(
        content_type.is_some_and(|value| value.split(';').next() == Some("text/event-stream")),
        "OpenCode event endpoint returned an unexpected content type"
    );
    let stream = response.bytes_stream().eventsource().map(|event| {
        let event = event.context("read OpenCode SSE frame")?;
        ensure!(
            event.event != "effect/http-api/stream/failure",
            "OpenCode stream reported a failure"
        );
        serde_json::from_str(&event.data).context("decode OpenCode SSE event")
    });
    Ok(Box::pin(stream))
}

fn check_status(response: Response) -> Result<Response> {
    let response = response.error_for_status()?;
    ensure!(
        response.status().is_success(),
        "unexpected OpenCode HTTP status {}",
        response.status()
    );
    Ok(response)
}

async fn send(request: RequestBuilder) -> Result<Response> {
    check_status(request.timeout(REQUEST_TIMEOUT).send().await?)
}

async fn response_data<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    Ok(send(request).await?.json::<Envelope<T>>().await?.data)
}

async fn acknowledge(request: RequestBuilder) -> Result<bool> {
    let response = request.timeout(REQUEST_TIMEOUT).send().await?;
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::CONFLICT
    ) {
        // The interaction can settle between receiving it and sending the reply.
        return Ok(false);
    }
    check_status(response)?;
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::agent::AgentKind;

    #[test]
    fn keeps_inline_settings_and_requires_permission_replies() {
        let original = r#"{
            // A JSONC configuration passed through to the child.
            "theme": "system",
            "policies": [{"action":"tool.use", "resource":"install:*", "effect":"deny"}],
        }"#;
        let parsed: Value = serde_json::from_str(&permission_config(original).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "system");
        assert_eq!(parsed["policies"][0]["action"], "tool.use");
        assert_eq!(parsed["policies"][1]["action"], "experimental.tool.auto");
        assert_eq!(parsed["policies"][1]["effect"], "deny");
    }

    #[test]
    fn write_resources_must_resolve_inside_the_current_run() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().canonicalize().unwrap();
        let artifacts = ArtifactPaths::with_timestamp(&target, AgentKind::OpenCode, "go", "run");
        artifacts.ensure_dir().unwrap();
        let valid = artifacts.rel("reports/depth.md");
        let absolute = artifacts.join("depth.md").to_str().unwrap().to_string();
        assert!(writes_run_dir(&[valid.clone(), absolute], &artifacts));

        let outside = target.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, artifacts.join("link")).unwrap();
        symlink(outside.join("missing.md"), artifacts.join("broken")).unwrap();

        assert!(!writes_run_dir(&[], &artifacts));
        for invalid in [
            "source.md".to_string(),
            artifacts.rel("../other-run/report.md"),
            artifacts.rel("link/new.md"),
            artifacts.rel("broken"),
            format!("other/{valid}"),
        ] {
            assert!(!writes_run_dir(&[valid.clone(), invalid], &artifacts));
        }
    }
}
