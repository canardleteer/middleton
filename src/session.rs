use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use opencode_rs::types::project::ModelRef;
use tracing::info;

use crate::agent::ReviewProfile;
use crate::opencode::{OpenCodeRuntime, v1, v2};
use crate::output::{
    log_missing_outputs, log_outputs_ready, missing_outputs, nudge_prompt, settle_outputs,
    verify_outputs,
};
use crate::paths::ArtifactPaths;
use crate::run_log::{ConfirmedAction, RunLog};

pub(crate) const SESSION_DEADLINE: Duration = Duration::from_secs(3600);
pub(crate) const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const DEFAULT_QUESTION_ANSWER: &str =
    "Use your best judgment and proceed without blocking.";
const MAX_BUILD_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionStep {
    Plan,
    Build,
}

impl SessionStep {
    pub(crate) fn agent(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
        }
    }
}

pub(crate) struct Phase<'a> {
    pub name: &'a str,
    pub profile: ReviewProfile,
    pub artifacts: &'a ArtifactPaths,
    pub run_log: &'a RunLog,
}

impl Phase<'_> {
    pub(crate) fn record_confirmed(
        &self,
        step: &'static str,
        kind: &'static str,
        detail: String,
    ) -> Result<()> {
        self.run_log.record_confirmed(ConfirmedAction {
            agent: "opencode",
            phase: self.name,
            step,
            kind,
            detail,
        })
    }
}

enum Session<'a> {
    V1(v1::Session<'a>),
    V2(v2::Session<'a>),
}

impl Session<'_> {
    fn id(&self) -> &str {
        match self {
            Self::V1(session) => session.id(),
            Self::V2(session) => session.id(),
        }
    }

    async fn run_step(&mut self, prompt: &str, step: SessionStep, phase: &Phase<'_>) -> Result<()> {
        let result = match self {
            Self::V1(session) => session.run_step(prompt, step, phase).await,
            Self::V2(session) => session.run_step(prompt, step, phase).await,
        };
        result.with_context(|| format!("run OpenCode {} step for {}", step.agent(), phase.name))
    }
}

pub async fn run_plan_build_phase(
    runtime: &OpenCodeRuntime,
    phase: Phase<'_>,
    plan_prompt: &str,
    build_prompt: &str,
    model: &ModelRef,
    expected_outputs: &[&Path],
) -> Result<String> {
    let title = format!("middleton: {}", phase.name);
    let mut session = match runtime {
        OpenCodeRuntime::V1 { client, .. } => {
            Session::V1(v1::Session::create(client, &title, model).await?)
        }
        OpenCodeRuntime::V2(server) => Session::V2(
            server
                .create_session(&phase.artifacts.target, &title, model)
                .await?,
        ),
    };
    info!(
        phase = phase.name,
        session_id = session.id(),
        "session created"
    );
    session
        .run_step(plan_prompt, SessionStep::Plan, &phase)
        .await?;

    let mut prompt = build_prompt.to_string();
    for attempt in 1..=MAX_BUILD_ATTEMPTS {
        session
            .run_step(&prompt, SessionStep::Build, &phase)
            .await?;
        let _ = settle_outputs(expected_outputs).await;

        let missing = missing_outputs(expected_outputs);
        if missing.is_empty() {
            log_outputs_ready(phase.name, attempt);
            info!(
                phase = phase.name,
                session_id = session.id(),
                "phase complete"
            );
            return Ok(session.id().to_string());
        }

        log_missing_outputs(phase.name, attempt, MAX_BUILD_ATTEMPTS, &missing);
        if attempt < MAX_BUILD_ATTEMPTS {
            prompt = nudge_prompt(&missing);
        }
    }

    verify_outputs(expected_outputs, phase.name)?;
    Ok(session.id().to_string())
}

pub(crate) fn is_read_permission(permission: &str) -> bool {
    permission.contains("read") || permission.contains("view") || permission.contains("list")
}

pub(crate) fn is_write_permission(permission: &str) -> bool {
    permission.contains("write") || permission.contains("edit") || permission.contains("create")
}
