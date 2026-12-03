//! Jira project management over Atlassian's hosted MCP service.
use crate::remote_mcp::{self, Bridge, Catalog, Upstream};
use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rmcp::model::{CallToolRequestParams, CallToolResponse};
use std::env;

pub const ENDPOINT: &str = "https://mcp.atlassian.com/v2/mcp?tools=all";
pub const TOKEN_ENV: &str = "ATLASSIAN_MCP_TOKEN";
pub const READ_TOKEN_ENV: &str = "ATLASSIAN_MCP_READ_TOKEN";
pub const EMAIL_ENV: &str = "JIRA_EMAIL";
pub const INSTRUCTIONS: &str = include_str!("instructions.md");

const CATALOG: Catalog = Catalog {
    name: "fridica-agent-jira",
    instructions: INSTRUCTIONS,
    allowed: &[
        "listJiraProjects",
        "getJiraIssue",
        "searchJiraIssuesUsingJql",
        "createJiraIssue",
        "editJiraIssue",
        "transitionJiraIssue",
        "listJiraIssueTransitions",
        "addOrEditJiraIssueComment",
        "listJiraIssueComments",
        "createJiraIssueLink",
        "listJiraIssueLinkTypes",
        "listJiraBoards",
        "listJiraBoardSprints",
        "getJiraBoardSprintData",
        "manageJiraSprint",
        "listJiraIssueAssignableUsers",
    ],
    required: None,
    unavailable: "Atlassian offered no supported Jira tools. Check the token's Jira agent-interface scopes and the organization's Rovo MCP permissions.",
};

// Positive list: newly discovered upstream tools cannot acquire write access here.
const READ_CATALOG: Catalog = Catalog {
    allowed: &[
        "listJiraProjects",
        "getJiraIssue",
        "searchJiraIssuesUsingJql",
        "listJiraIssueTransitions",
        "listJiraIssueLinkTypes",
        "listJiraBoards",
        "listJiraBoardSprints",
        "getJiraBoardSprintData",
        "listJiraIssueAssignableUsers",
        "listJiraIssueComments",
    ],
    ..CATALOG
};

/// Attach the installed stdio bridge to a worker's explicit MCP configuration.
pub fn jira(command: impl Into<String>) -> crate::McpServer {
    crate::McpServer {
        name: "jira".into(),
        command: command.into(),
        args: vec![],
        env_vars: vec![TOKEN_ENV.into(), EMAIL_ENV.into()],
        auto_approve: false,
    }
}

fn authorization(token: &str, email: &str) -> Result<String> {
    ensure!(
        !token.trim().is_empty()
            && !token.chars().any(char::is_whitespace)
            && !token.chars().any(char::is_control),
        "set a valid Atlassian API token on this worker"
    );
    if email.is_empty() {
        return Ok(format!("Bearer {token}"));
    }
    ensure!(
        !email.contains(':')
            && !email.chars().any(char::is_control)
            && !email.chars().any(char::is_whitespace),
        "set a valid JIRA_EMAIL on this worker"
    );
    Ok(format!(
        "Basic {}",
        STANDARD.encode(format!("{email}:{token}"))
    ))
}

fn worker_authorization(variable: &str) -> Result<String> {
    // Claude expands an unset forwarded variable to the empty string.
    let token = env::var_os(variable)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("set {variable} on this worker"))?
        .into_string()
        .map_err(|_| anyhow!("invalid Atlassian API token encoding"))?;
    let email = match env::var(EMAIL_ENV) {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => String::new(),
        Err(_) => return Err(anyhow!("set a valid JIRA_EMAIL on this worker")),
    };
    authorization(&token, &email)
}

/// Serve the discovered Jira project management tools over stdio.
pub async fn run() -> Result<()> {
    let (bridge, upstream) =
        remote_mcp::connect(ENDPOINT, worker_authorization(TOKEN_ENV)?, CATALOG).await?;
    remote_mcp::serve(bridge, upstream).await
}

/// Serve only read operations with the separately provisioned reader credential.
pub async fn run_read_only() -> Result<()> {
    let (bridge, upstream) = remote_mcp::connect(
        ENDPOINT,
        worker_authorization(READ_TOKEN_ENV)?,
        READ_CATALOG,
    )
    .await?;
    remote_mcp::serve(bridge, upstream).await
}

/// Check tool discovery and read project metadata for the site specified by JIRA_CLOUD_ID.
pub async fn probe() -> Result<usize> {
    probe_at(
        ENDPOINT,
        worker_authorization(TOKEN_ENV)?,
        env::var("JIRA_CLOUD_ID").ok(),
    )
    .await
}

/// Verify access using the same reader credential as a read-only job.
pub async fn probe_read_only() -> Result<usize> {
    probe_at(
        ENDPOINT,
        worker_authorization(READ_TOKEN_ENV)?,
        env::var("JIRA_CLOUD_ID").ok(),
    )
    .await
}

async fn probe_at(
    endpoint: &str,
    authorization: String,
    cloud_id: Option<String>,
) -> Result<usize> {
    let (bridge, upstream) = remote_mcp::connect(endpoint, authorization, CATALOG).await?;
    let result = check_projects(&bridge, &upstream, cloud_id.as_deref()).await;
    let _ = upstream.cancel().await;
    result
}

async fn check_projects(
    bridge: &Bridge,
    upstream: &Upstream,
    cloud_id: Option<&str>,
) -> Result<usize> {
    ensure!(
        bridge.tools.iter().any(|tool| tool.name == "listJiraProjects"),
        "Atlassian did not offer listJiraProjects. Check the token's read:jira:agent-interface scope."
    );
    let site = cloud_id.filter(|id| !id.trim().is_empty()).ok_or_else(|| {
        anyhow!("Jira tools discovered. Set JIRA_CLOUD_ID to check project access on the intended site.")
    })?;
    let mut args = serde_json::Map::new();
    args.insert("cloudId".into(), site.into());
    let request = CallToolRequestParams::new("listJiraProjects").with_arguments(args);
    let response = upstream.call_tool_once(request).await;
    ensure!(
        matches!(response, Ok(CallToolResponse::Complete(result)) if result.is_error != Some(true)),
        "Jira project listing failed. Check JIRA_CLOUD_ID, the token scopes and permission to browse projects."
    );
    Ok(bridge.tools.len())
}

#[cfg(test)]
mod tests;
