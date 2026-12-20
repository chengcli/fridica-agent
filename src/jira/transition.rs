//! Single-attempt transition for a host that has already journaled the intent.
use super::{authorization, remote_mcp, Catalog, CATALOG, ENDPOINT};
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult};
use serde_json::{json, Map, Value};
use std::time::Duration;
use tokio::time::timeout;

const TOOL: &str = "transitionJiraIssue";
const ONLY_TRANSITION: Catalog = Catalog {
    allowed: &[TOOL],
    required: Some(TOOL),
    ..CATALOG
};

/// The caller supplies the authorized Jira Cloud UUID or site origin and
/// immutable issue ID. Select the transition ID from the current workflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transition<'a> {
    pub cloud_id: &'a str,
    pub issue_id: &'a str,
    pub transition_id: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum TransitionOutcome {
    /// Local validation, connection or discovery failed before a tool call.
    NotSent,
    /// The tool returned a matching issue. Verify its status independently.
    NeedsReadback,
    /// The attempt may have applied. Reconcile before any further mutation.
    Unknown,
}

fn valid_cloud(cloud: &str) -> bool {
    if let Some(site) = cloud
        .strip_prefix("https://")
        .and_then(|s| s.strip_suffix(".atlassian.net"))
    {
        return (1..=63).contains(&site.len())
            && !site.starts_with('-')
            && !site.ends_with('-')
            && site
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    }
    cloud.len() == 36
        && cloud.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit())
}

// Require the advertised object shape. Never supply additional workflow
// fields or try a second encoding if the provider changes its schema.
fn compatible(schema: &Map<String, Value>) -> bool {
    let Some(props) = schema.get("properties") else {
        return false;
    };
    let accepts = |required: Option<&Value>, keys: &[&str]| {
        required.is_some_and(|v| {
            v.as_array().is_some_and(|names| {
                names.len() == keys.len() && keys.iter().all(|key| names.iter().any(|v| v == key))
            })
        })
    };
    let transition = &props["transition"];
    schema.get("type").and_then(Value::as_str) == Some("object")
        && accepts(
            schema.get("required"),
            &["cloudId", "issueIdOrKey", "transition"],
        )
        && props["cloudId"]["type"] == "string"
        && props["issueIdOrKey"]["type"] == "string"
        && transition["type"] == "object"
        && accepts(transition.get("required"), &["id"])
        && transition["properties"]["id"]["type"] == "string"
}

fn matching_issue(result: &CallToolResult, issue_id: &str) -> bool {
    let [block] = result.content.as_slice() else {
        return false;
    };
    let Some(payload) = block
        .as_text()
        .and_then(|text| serde_json::from_str::<Value>(&text.text).ok())
    else {
        return false;
    };
    result.is_error != Some(true)
        && result
            .structured_content
            .as_ref()
            .is_none_or(|v| v == &payload)
        && payload["error"].is_null()
        && payload["errors"].is_null()
        && payload["success"] != false
        && payload["data"]["id"] == issue_id
        && payload["data"]["fields"]["status"]["id"]
            .as_str()
            .is_some_and(valid_id)
}

/// Invoke only `transitionJiraIssue`, at most once. The host must reserve
/// this exact action durably before calling and treat cancellation or crash
/// as unknown. No result confirms Jira's final state.
pub async fn transition_once(
    token: &str,
    email: &str,
    target: Transition<'_>,
) -> TransitionOutcome {
    let Ok(auth) = authorization(token, email) else {
        return TransitionOutcome::NotSent;
    };
    transition_at(ENDPOINT, auth, target, Duration::from_secs(30)).await
}

pub(super) async fn transition_at(
    endpoint: &str,
    auth: String,
    target: Transition<'_>,
    call_timeout: Duration,
) -> TransitionOutcome {
    use TransitionOutcome::*;
    if !valid_cloud(target.cloud_id)
        || !valid_id(target.issue_id)
        || !valid_id(target.transition_id)
    {
        return NotSent;
    }
    let Ok(Ok((bridge, upstream))) = timeout(
        Duration::from_secs(40),
        remote_mcp::connect(endpoint, auth, ONLY_TRANSITION),
    )
    .await
    else {
        return NotSent;
    };
    let outcome = if bridge.tools.len() == 1 && compatible(&bridge.tools[0].input_schema) {
        let args = Map::from_iter([
            ("cloudId".into(), target.cloud_id.into()),
            ("issueIdOrKey".into(), target.issue_id.into()),
            ("transition".into(), json!({"id":target.transition_id})),
        ]);
        let request = CallToolRequestParams::new(TOOL).with_arguments(args);
        match timeout(call_timeout, upstream.call_tool_once(request)).await {
            Ok(Ok(CallToolResponse::Complete(result)))
                if matching_issue(&result, target.issue_id) =>
            {
                NeedsReadback
            }
            _ => Unknown,
        }
    } else {
        NotSent
    };
    let _ = timeout(Duration::from_secs(1), upstream.cancel()).await;
    outcome
}
