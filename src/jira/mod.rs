//! Jira project management over Atlassian's hosted MCP service.
use crate::remote_mcp::{self, Bridge, Catalog, Upstream};
use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rmcp::model::{CallToolRequestParams, CallToolResponse};
use std::{collections::HashSet, env};

mod transition;
pub use transition::{transition_once, Transition, TransitionOutcome};

pub const ENDPOINT: &str = "https://mcp.atlassian.com/v2/mcp?tools=all";
pub const TOKEN_ENV: &str = "JIRA_API_TOKEN";
/// Compatibility alias for hosts that select the read-only catalog.
pub const READ_TOKEN_ENV: &str = TOKEN_ENV;
pub const EMAIL_ENV: &str = "JIRA_EMAIL";
pub const INSTRUCTIONS: &str = include_str!("instructions.md");

const CATALOG: Catalog = Catalog {
    version: env!("CARGO_PKG_VERSION"),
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

fn worker_authorization() -> Result<String> {
    // Claude expands an unset forwarded variable to the empty string.
    let token = env::var_os(TOKEN_ENV)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("set {TOKEN_ENV} on this worker"))?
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
        remote_mcp::connect(ENDPOINT, worker_authorization()?, CATALOG).await?;
    remote_mcp::serve(bridge, upstream).await
}

/// Expose only read operations using the same Jira credential.
pub async fn run_read_only() -> Result<()> {
    let (bridge, upstream) =
        remote_mcp::connect(ENDPOINT, worker_authorization()?, READ_CATALOG).await?;
    remote_mcp::serve(bridge, upstream).await
}

/// Check tool discovery and read project metadata for the site specified by JIRA_CLOUD_ID.
pub async fn probe() -> Result<usize> {
    probe_at(
        ENDPOINT,
        worker_authorization()?,
        env::var("JIRA_CLOUD_ID").ok(),
        CATALOG,
    )
    .await
}

/// Verify access through the read-only tool catalog.
pub async fn probe_read_only() -> Result<usize> {
    probe_at(
        ENDPOINT,
        worker_authorization()?,
        env::var("JIRA_CLOUD_ID").ok(),
        READ_CATALOG,
    )
    .await
}

async fn probe_at(
    endpoint: &str,
    authorization: String,
    cloud_id: Option<String>,
    catalog: Catalog,
) -> Result<usize> {
    let (bridge, upstream) = remote_mcp::connect(endpoint, authorization, catalog).await?;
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

/// The search tool a [`Board`] calls.
const SEARCH: &str = "searchJiraIssuesUsingJql";
/// Atlassian returns at most this many issues a page.
const PAGE: usize = 100;

/// Pagination evidence for the issues visible to the connected account.
/// No collection of pages guarantees an atomic snapshot of Jira.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Coverage {
    /// Explicit last page, with no dropped rows or contradictory metadata.
    Complete,
    /// The issue limit or bounded page budget cut the search short.
    Truncated,
    /// The reply lacked reliable pagination evidence or repeated an issue.
    Uncertain,
}

/// Rows in query order, including any partial prefix.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchResult {
    pub issues: Vec<serde_json::Value>,
    pub coverage: Coverage,
}

// A moving page boundary can repeat one issue while skipping another.
fn distinct_issues(issues: &[serde_json::Value]) -> bool {
    let mut keys = HashSet::new();
    let mut ids = HashSet::new();
    issues.iter().all(|issue| {
        issue["key"]
            .as_str()
            .is_some_and(|key| !key.trim().is_empty() && keys.insert(key))
            && issue["id"].as_str().is_none_or(|id| ids.insert(id))
    })
}

/// A read-only Jira connection for a program that polls a board itself,
/// without an agent in between: one search per call, no writes offered.
pub struct Board {
    bridge: Bridge,
    upstream: Upstream,
}

impl Board {
    /// Connect with the token alone (a scoped or service-account token), or
    /// with the token owner's email for a personal token.
    pub async fn connect(token: &str, email: &str) -> Result<Self> {
        Self::connect_at(ENDPOINT, authorization(token, email)?).await
    }

    async fn connect_at(endpoint: &str, authorization: String) -> Result<Self> {
        let (bridge, upstream) = remote_mcp::connect(endpoint, authorization, READ_CATALOG).await?;
        if !bridge.tools.iter().any(|tool| tool.name == SEARCH) {
            let _ = upstream.cancel().await;
            return Err(anyhow!(
                "Atlassian did not offer {SEARCH}. Check the token's search:jira:agent-interface scope."
            ));
        }
        Ok(Self { bridge, upstream })
    }

    /// Up to `limit` issues matching `jql` on the site, each as Atlassian
    /// returns it (`key`, `fields`), in the query's order. `view` is the
    /// tool's preset (`compact` when `None`; resolution dates need
    /// `evidence`). An upstream error never reaches the message.
    /// Use [`Self::search_with_coverage`] for decisions that depend on absence.
    pub async fn search(
        &self,
        cloud_id: &str,
        jql: &str,
        fields: &[&str],
        view: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        Ok(self
            .search_with_coverage(cloud_id, jql, fields, view, limit)
            .await?
            .issues)
    }

    /// Like [`Self::search`], with pagination coverage. Only a complete result
    /// can support an absence check. Callers must still validate required
    /// fields and the account's visibility for their query.
    pub async fn search_with_coverage(
        &self,
        cloud_id: &str,
        jql: &str,
        fields: &[&str],
        view: Option<&str>,
        limit: usize,
    ) -> Result<SearchResult> {
        use serde_json::{json, Value};
        ensure!(
            self.bridge.tools.iter().any(|tool| tool.name == SEARCH),
            "Jira search is not available"
        );
        let mut issues: Vec<Value> = Vec::new();
        let mut token: Option<String> = None;
        let mut seen = HashSet::new();
        let mut coverage = Coverage::Truncated;
        let mut expected_total = None;
        // One page more than the limit needs, so a short page cannot loop.
        for _ in 0..limit.div_ceil(PAGE) + 1 {
            if issues.len() >= limit {
                break;
            }
            let mut args = serde_json::Map::new();
            args.insert("cloudId".into(), cloud_id.into());
            args.insert("jql".into(), jql.into());
            args.insert("fields".into(), json!(fields));
            args.insert("maxResults".into(), json!((limit - issues.len()).min(PAGE)));
            if let Some(view) = view {
                args.insert("view".into(), view.into());
            }
            if let Some(token) = &token {
                args.insert("nextPageToken".into(), token.as_str().into());
            }
            let request = CallToolRequestParams::new(SEARCH).with_arguments(args);
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                self.upstream.call_tool_once(request),
            )
            .await
            .map_err(|_| anyhow!("Jira search timed out"))?;
            let Ok(CallToolResponse::Complete(result)) = response else {
                return Err(anyhow!("Jira search failed"));
            };
            ensure!(result.is_error != Some(true), "Jira search was refused");
            let page = serde_json::to_value(&result)
                .ok()
                .and_then(|v| {
                    let text = v["content"]
                        .as_array()?
                        .iter()
                        .find_map(|c| c["text"].as_str())?;
                    serde_json::from_str::<Value>(text).ok()
                })
                .ok_or_else(|| anyhow!("Jira search returned an unreadable page"))?;
            let data = &page["data"];
            let rows = data["issues"]
                .as_array()
                .ok_or_else(|| anyhow!("Jira search returned an unreadable page"))?;
            let remaining = limit - issues.len();
            issues.extend(rows.iter().take(remaining).cloned());
            if rows.len() > remaining {
                // Even an explicit last page can overrun maxResults.
                break;
            }
            if !data["total"].is_null() {
                let total = data["total"].as_u64();
                if total.is_none() || (expected_total.is_some() && expected_total != total) {
                    coverage = Coverage::Uncertain;
                    break;
                }
                expected_total = total;
            }
            if data["isLast"] == true {
                coverage = if data["nextPageToken"].is_null()
                    && expected_total.is_none_or(|n| n == issues.len() as u64)
                    && distinct_issues(&issues)
                {
                    Coverage::Complete
                } else {
                    Coverage::Uncertain
                };
                break;
            }
            let next = data["nextPageToken"].as_str().unwrap_or_default();
            if next.trim().is_empty()
                || rows.is_empty()
                || !(data["isLast"].is_null() || data["isLast"] == false)
            {
                coverage = Coverage::Uncertain;
                break;
            }
            ensure!(seen.insert(next.to_owned()), "Jira search repeated a page");
            token = Some(next.to_owned());
        }
        Ok(SearchResult { issues, coverage })
    }

    /// End the session. Dropping the board also ends it, less promptly.
    pub async fn close(self) {
        let _ = self.upstream.cancel().await;
    }
}

#[cfg(test)]
mod tests;
