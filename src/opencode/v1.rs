use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use opencode_rs::Client;
use opencode_rs::sse::SseSubscription;
use opencode_rs::types::event::Event;
use opencode_rs::types::message::{PromptPart, PromptRequest};
use opencode_rs::types::permission::{PermissionReply, PermissionReplyRequest, PermissionRequest};
use opencode_rs::types::project::ModelRef;
use opencode_rs::types::question::{QuestionReply, QuestionRequest};
use opencode_rs::types::session::{CreateSessionRequest, SessionStatusInfo};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{debug, warn};

use crate::agent::{ReviewProfile, opencode_permission_reply};
use crate::session::{
    DEFAULT_QUESTION_ANSWER, INACTIVITY_TIMEOUT, Phase, SESSION_DEADLINE, SessionStep,
    is_read_permission, is_write_permission,
};

const IDLE_GRACE: Duration = Duration::from_secs(2);

pub(crate) struct Session<'a> {
    client: &'a Client,
    id: String,
    model: &'a ModelRef,
}

impl<'a> Session<'a> {
    pub(crate) async fn create(
        client: &'a Client,
        title: &str,
        model: &'a ModelRef,
    ) -> Result<Self> {
        let session = client
            .sessions()
            .create(&CreateSessionRequest {
                title: Some(title.to_string()),
                ..Default::default()
            })
            .await
            .context("create OpenCode 1.x session")?;
        Ok(Self {
            client,
            id: session.id,
            model,
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) async fn run_step(
        &self,
        prompt: &str,
        step: SessionStep,
        phase: &Phase<'_>,
    ) -> Result<()> {
        let mut subscription = self
            .client
            .subscribe_session(&self.id)
            .context("subscribe to OpenCode 1.x session events")?;
        timeout(Duration::from_secs(15), subscription.wait_ready())
            .await
            .context("wait for OpenCode 1.x event stream")??;

        let request = PromptRequest {
            parts: vec![PromptPart::Text {
                text: prompt.to_string(),
                synthetic: None,
                ignored: None,
                metadata: None,
            }],
            message_id: None,
            model: Some(self.model.clone()),
            agent: Some(step.agent().to_string()),
            no_reply: None,
            system: None,
            variant: None,
        };

        self.client
            .messages()
            .prompt_async(&self.id, &request)
            .await
            .with_context(|| format!("send {} prompt to session {}", step.agent(), self.id))?;

        timeout(
            SESSION_DEADLINE,
            self.wait_until_idle(&mut subscription, step, phase),
        )
        .await
        .with_context(|| format!("session {} timed out after 1 hour", self.id))?
    }

    async fn wait_until_idle(
        &self,
        subscription: &mut SseSubscription<Event>,
        step: SessionStep,
        phase: &Phase<'_>,
    ) -> Result<()> {
        let mut last_activity = Instant::now();
        let idle_grace_deadline = last_activity + IDLE_GRACE;
        let mut observed_busy = false;
        let mut sse_active = true;
        let mut poll_interval = interval(Duration::from_secs(1));
        poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            if last_activity.elapsed() >= INACTIVITY_TIMEOUT {
                bail!(
                    "session {} timed out after 5 minutes without activity",
                    self.id
                );
            }

            tokio::select! {
                biased;
                maybe_event = subscription.recv(), if sse_active => {
                    match maybe_event {
                        Some(Event::SessionIdle { .. }) => return Ok(()),
                        Some(Event::SessionError { properties }) => {
                            let message = properties.error
                                .map(|error| format!("{error:?}"))
                                .unwrap_or_else(|| "unknown session error".to_string());
                            bail!("session {} failed: {message}", self.id);
                        }
                        Some(Event::PermissionAsked { properties }) => {
                            self.reply_permission(&properties.request, step, phase).await?;
                            last_activity = Instant::now();
                        }
                        Some(Event::QuestionAsked { properties }) => {
                            self.reply_question(&properties.request, phase).await?;
                            last_activity = Instant::now();
                        }
                        Some(Event::MessagePartUpdated { .. } | Event::MessagePartDelta { .. }
                            | Event::MessageUpdated { .. }) => {
                            last_activity = Instant::now();
                        }
                        Some(_) => {}
                        None => {
                            warn!(session_id = self.id, "SSE stream closed; falling back to polling");
                            sse_active = false;
                            continue;
                        }
                    }
                    observed_busy = true;
                }
                _ = poll_interval.tick() => {
                    if self.handle_pending_interactions(step, phase).await? {
                        last_activity = Instant::now();
                        observed_busy = true;
                        continue;
                    }
                    match self.client.sessions().status_for(&self.id).await {
                        Ok(SessionStatusInfo::Busy | SessionStatusInfo::Retry { .. }) => {
                            last_activity = Instant::now();
                            observed_busy = true;
                        }
                        Ok(SessionStatusInfo::Idle) if observed_busy || Instant::now() >= idle_grace_deadline => {
                            return Ok(());
                        }
                        Ok(SessionStatusInfo::Idle | SessionStatusInfo::Unknown) => {}
                        Err(error) => warn!(session_id = self.id, %error, "failed to poll session status"),
                    }
                }
            }
        }
    }

    async fn handle_pending_interactions(
        &self,
        step: SessionStep,
        phase: &Phase<'_>,
    ) -> Result<bool> {
        let permissions = self
            .client
            .permissions()
            .list()
            .await
            .unwrap_or_else(|error| {
                warn!(session_id = self.id, %error, "failed to list permissions");
                Vec::new()
            });
        if let Some(permission) = permissions
            .into_iter()
            .find(|request| request.session_id == self.id)
        {
            self.reply_permission(&permission, step, phase).await?;
            return Ok(true);
        }

        let questions = self.client.question().list().await.unwrap_or_else(|error| {
            warn!(session_id = self.id, %error, "failed to list questions");
            Vec::new()
        });
        if let Some(question) = questions
            .into_iter()
            .find(|request| request.session_id == self.id)
        {
            self.reply_question(&question, phase).await?;
            return Ok(true);
        }

        Ok(false)
    }

    async fn reply_permission(
        &self,
        request: &PermissionRequest,
        step: SessionStep,
        phase: &Phase<'_>,
    ) -> Result<()> {
        let reply = permission_reply(request, phase.profile, step, &phase.artifacts.rel_prefix);
        self.client
            .permissions()
            .reply(
                &request.id,
                &PermissionReplyRequest {
                    reply,
                    message: None,
                },
            )
            .await
            .with_context(|| format!("reply to permission request {}", request.id))?;

        if reply == PermissionReply::Once {
            let patterns = request.patterns.join(", ");
            let detail = if patterns.is_empty() {
                request.permission.clone()
            } else {
                format!("{} patterns=[{patterns}]", request.permission)
            };
            phase.record_confirmed(step.agent(), "permission", detail)?;
        } else {
            debug!(request_id = %request.id, permission = %request.permission, ?step, "denied permission");
        }
        Ok(())
    }

    async fn reply_question(&self, question: &QuestionRequest, phase: &Phase<'_>) -> Result<()> {
        let answers = question
            .questions
            .iter()
            .map(|info| {
                vec![
                    info.options
                        .first()
                        .map_or(DEFAULT_QUESTION_ANSWER, |option| &option.label)
                        .to_string(),
                ]
            })
            .collect();
        self.client
            .question()
            .reply(&question.id, &QuestionReply { answers })
            .await
            .with_context(|| format!("reply to question request {}", question.id))?;

        let summary = question
            .questions
            .iter()
            .map(|info| info.header.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        let detail = if summary.is_empty() {
            format!("question_id={}", question.id)
        } else {
            format!("question_id={} topics=[{summary}]", question.id)
        };
        phase.record_confirmed("question", "question", detail)
    }
}

fn permission_reply(
    request: &PermissionRequest,
    profile: ReviewProfile,
    step: SessionStep,
    write_prefix: &str,
) -> PermissionReply {
    let permission = request.permission.to_ascii_lowercase();
    let writes_artifact_dir_only = !request.patterns.is_empty()
        && request
            .patterns
            .iter()
            .all(|path| crate::paths::allows_write_path(path, write_prefix, Path::new("")));
    if opencode_permission_reply(
        profile,
        &permission,
        step == SessionStep::Plan,
        writes_artifact_dir_only,
        is_read_permission(&permission),
        is_write_permission(&permission),
    ) {
        PermissionReply::Once
    } else {
        PermissionReply::Reject
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const TEST_WRITE_PREFIX: &str = ".middleton/opencode/kimi-k2-5/20250602-1430";

    fn request(permission: &str, patterns: &[&str]) -> PermissionRequest {
        PermissionRequest {
            id: "req-1".to_string(),
            session_id: "sess-1".to_string(),
            permission: permission.to_string(),
            patterns: patterns
                .iter()
                .map(|pattern| (*pattern).to_string())
                .collect(),
            metadata: None,
            always: Vec::new(),
            tool: None,
        }
    }

    #[test]
    fn repository_plan_allows_reads_git_and_web() {
        assert_eq!(
            permission_reply(
                &request("file.read", &["src/main.rs"]),
                ReviewProfile::Repository,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Once
        );
        assert_eq!(
            permission_reply(
                &request("bash.execute", &["git log --oneline -20"]),
                ReviewProfile::Repository,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Once
        );
        assert_eq!(
            permission_reply(
                &request("network.fetch", &["https://example.com"]),
                ReviewProfile::Repository,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Once
        );
    }

    #[test]
    fn documents_plan_allows_web_not_shell() {
        assert_eq!(
            permission_reply(
                &request("network.fetch", &["https://example.com"]),
                ReviewProfile::Documents,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Once
        );
        assert_eq!(
            permission_reply(
                &request("bash.execute", &["git log"]),
                ReviewProfile::Documents,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Reject
        );
    }

    #[test]
    fn plan_rejects_install() {
        assert_eq!(
            permission_reply(
                &request("tool.install", &["cargo"]),
                ReviewProfile::Repository,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Reject
        );
    }

    #[test]
    fn plan_rejects_writes() {
        assert_eq!(
            permission_reply(
                &request(
                    "file.write",
                    &["/repo/.middleton/opencode/kimi-k2-5/20250602-1430/DEPTH.md"],
                ),
                ReviewProfile::Repository,
                SessionStep::Plan,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Reject
        );
    }

    #[test]
    fn build_allows_middleton_writes_only() {
        assert_eq!(
            permission_reply(
                &request(
                    "file.write",
                    &["/repo/.middleton/opencode/kimi-k2-5/20250602-1430/DEPTH.md"],
                ),
                ReviewProfile::Repository,
                SessionStep::Build,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Once
        );
        assert_eq!(
            permission_reply(
                &request("file.write", &["/repo/src/main.rs"]),
                ReviewProfile::Repository,
                SessionStep::Build,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Reject
        );
    }

    #[test]
    fn build_rejects_execution() {
        assert_eq!(
            permission_reply(
                &request("bash.execute", &["cargo run -p rebuild-rs"]),
                ReviewProfile::Repository,
                SessionStep::Build,
                TEST_WRITE_PREFIX,
            ),
            PermissionReply::Reject
        );
    }
}
