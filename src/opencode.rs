use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use opencode_rs::server::{ManagedServer, ServerOptions};
use opencode_rs::types::project::ModelRef;
use opencode_rs::{Client, ClientBuilder};
use tokio::process::Command;
use tokio::time::timeout;
use url::Url;

pub(crate) mod v1;
pub(crate) mod v2;

pub enum OpenCodeRuntime {
    V1 {
        server: ManagedServer,
        client: Client,
    },
    V2(v2::Server),
}

#[derive(Debug, PartialEq, Eq)]
enum Version {
    V1,
    V2,
}

impl Version {
    fn parse(output: &str) -> Result<Self> {
        let version = output
            .split_whitespace()
            .last()
            .context("empty OpenCode version")?;
        let release = version
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or(version);
        let numbers = release
            .split('.')
            .map(str::parse::<u32>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("parse OpenCode version")?;
        match numbers.as_slice() {
            [1, _, _] => Ok(Self::V1),
            [2, minor, patch] if (*minor, *patch) >= (5, 1) => Ok(Self::V2),
            _ => {
                bail!("unsupported OpenCode {version}; use 1.x or 2.5.1 or later in the 2.x series")
            }
        }
    }
}

async fn detect_version(binary: &str) -> Result<Version> {
    let output = timeout(
        Duration::from_secs(15),
        Command::new(binary)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out running opencode --version")?
    .context("run opencode --version")?;
    ensure!(
        output.status.success(),
        "opencode --version exited with {}",
        output.status
    );
    Version::parse(std::str::from_utf8(&output.stdout).context("decode OpenCode version")?)
}

pub fn opencode_go_model(model_id: &str) -> ModelRef {
    let model_id = model_id.strip_prefix("opencode-go/").unwrap_or(model_id);
    ModelRef {
        provider_id: Some("opencode-go".to_string()),
        model_id: Some(model_id.to_string()),
        variant: None,
        extra: serde_json::Value::Null,
    }
}

pub fn model_ref_label(model: &ModelRef) -> String {
    format!(
        "{}/{}",
        model.provider_id.as_deref().unwrap_or("unknown"),
        model.model_id.as_deref().unwrap_or("unknown")
    )
}

pub async fn start_runtime(
    target: &Path,
    hostname: &str,
    opencode_bin: &str,
) -> Result<OpenCodeRuntime> {
    let version = detect_version(opencode_bin)
        .await
        .context("start opencode serve")?;
    match version {
        Version::V1 => {
            let server = ManagedServer::start(
                ServerOptions::new()
                    .directory(target)
                    .hostname(hostname)
                    .binary(opencode_bin),
            )
            .await
            .context("start opencode serve")?;

            match build_client(server.url(), target) {
                Ok(client) => Ok(OpenCodeRuntime::V1 { server, client }),
                Err(error) => {
                    if let Err(shutdown) = server.stop().await {
                        tracing::warn!(%shutdown, "stop OpenCode server after client setup failed");
                    }
                    Err(error)
                }
            }
        }
        Version::V2 => Ok(OpenCodeRuntime::V2(
            v2::Server::start(target, hostname, opencode_bin)
                .await
                .context("start opencode serve")?,
        )),
    }
}

fn build_client(base_url: &Url, target: &Path) -> Result<Client> {
    ClientBuilder::new()
        .base_url(base_url.to_string())
        .directory(target.to_string_lossy())
        .timeout_secs(3600)
        .build()
        .context("build OpenCode client")
}

pub async fn stop_runtime(runtime: OpenCodeRuntime) -> Result<()> {
    match runtime {
        OpenCodeRuntime::V1 { server, .. } => server.stop().await.context("stop opencode serve"),
        OpenCodeRuntime::V2(server) => server.stop().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_published_version_output() {
        assert_eq!(Version::parse("1.15.12\n").unwrap(), Version::V1);
        assert_eq!(Version::parse("opencode v2.5.1\n").unwrap(), Version::V2);
        assert!(Version::parse("opencode v2.4.0").is_err());
        assert!(Version::parse("unexpected output").is_err());
    }

    #[test]
    fn accepts_bare_and_provider_qualified_go_models() {
        for model in ["minimax-m3.1-flash", "opencode-go/minimax-m3.1-flash"] {
            let model = opencode_go_model(model);
            assert_eq!(model.provider_id.as_deref(), Some("opencode-go"));
            assert_eq!(model.model_id.as_deref(), Some("minimax-m3.1-flash"));
        }
    }
}

#[cfg(unix)]
#[cfg(test)]
mod protocol_tests;
