//! Codex `app-server` JSON-RPC. Server requests outside the approval
//! allowlist are declined.
use crate::{
    session::{Session, WireError},
    ApprovalDecision, ApprovalRequest, Spec,
};
use serde_json::{json, Value};
/// Codex features turned off for every session.
pub const FEATURES_OFF: [&str; 14] = [
    "web_search=\"disabled\"",
    "allow_login_shell=false",
    "features.apps=false",
    "features.plugins=false",
    "features.hooks=false",
    "features.multi_agent=false",
    "features.browser_use=false",
    "features.computer_use=false",
    "features.image_generation=false",
    "features.shell_snapshot=false",
    "features.memories=false",
    "features.skill_search=false",
    "features.skip_host_skill_discovery=true",
    "features.code_mode=false",
];
/// The `codex app-server` command line, with the given MCP servers disabled.
pub fn command(spec: &Spec, disabled_mcp: &[String]) -> Vec<String> {
    let mut settings = FEATURES_OFF.map(str::to_owned).to_vec();
    settings.push("features.code_mode_host=true".into());
    settings.push(format!(
        "sandbox_workspace_write.network_access={}",
        !spec.policy.network.is_empty()
    ));
    if spec.policy.approvals == "never" {
        settings.push("features.request_permissions_tool=false".into());
    }
    if !spec.reasoning_effort.is_empty() {
        settings.push(format!(
            "model_reasoning_effort={}",
            json!(spec.reasoning_effort)
        ));
    }
    for name in disabled_mcp {
        settings.push(format!("mcp_servers.{name}.enabled=false"));
    }
    for server in &spec.mcp_servers {
        // Replace the entire entry, rather than merging ambient URL/env/headers.
        settings.push(format!(
            "mcp_servers.{}={{command={},args={},env_vars={},enabled=true{}}}",
            server.name,
            json!(server.command),
            json!(server.args),
            json!(server.env_vars),
            if server.auto_approve {
                ",default_tools_approval_mode=\"approve\""
            } else {
                ""
            }
        ));
    }
    let mut words = vec!["codex".into(), "app-server".into()];
    for setting in settings {
        words.extend(["-c".into(), setting]);
    }
    words
}
pub fn sandbox_mode(spec: &Spec) -> &'static str {
    if spec.confined || spec.policy.mode == "full" {
        "danger-full-access"
    } else if spec.policy.mode == "read-only" {
        "read-only"
    } else {
        "workspace-write"
    }
}
pub fn sandbox_policy(spec: &Spec) -> Value {
    match sandbox_mode(spec) {
        "danger-full-access" => json!({"type":"dangerFullAccess"}),
        "read-only" => {
            json!({"type":"readOnly","networkAccess":!spec.policy.network.is_empty()})
        }
        _ => {
            json!({"type":"workspaceWrite","networkAccess":!spec.policy.network.is_empty(),"writableRoots":[]})
        }
    }
}
fn cwd(spec: &Spec, params: &mut Value) {
    if !spec.cwd.starts_with("~") {
        params["cwd"] = json!(spec.cwd);
    }
}
pub(crate) async fn handshake(s: &mut Session) -> Result<(), WireError> {
    let client = &s.options.client;
    let info = json!({"name":client.name,"title":client.title,"version":client.version});
    s.request(
        "initialize",
        json!({"clientInfo":info,"capabilities":{"experimentalApi":false}}),
    )
    .await?;
    s.send(json!({"method":"initialized","params":{}})).await?;
    if s.spec.forbid_mcp {
        let config = s.request("config/read", json!({})).await?;
        if !config["config"].is_object()
            || ["mcp_servers", "mcpServers"].iter().any(|key| {
                config["config"][key]
                    .as_object()
                    .map_or(!config["config"][key].is_null(), |servers| {
                        servers.values().any(|v| v["enabled"] != false)
                    })
            })
        {
            return Err(WireError::refusal(
                "codex_mcp_incompatible_with_scoped_fetch",
            ));
        }
    }
    let mut params =
        json!({"sandbox":sandbox_mode(&s.spec),"developerInstructions":s.spec.instructions});
    cwd(&s.spec, &mut params);
    if s.spec.policy.approvals == "auto" {
        params["approvalPolicy"] = json!("on-request");
        params["approvalsReviewer"] = json!("auto_review");
    } else {
        params["approvalPolicy"] = json!(s.spec.policy.approvals);
    }
    if !s.spec.model.is_empty() {
        params["model"] = json!(s.spec.model);
    }
    let mut thread = Value::Null;
    // Only the thread id is read back. Without excludeTurns the reply carries
    // the whole conversation on one line, and a long one exceeds LINE_LIMIT.
    if !s.fork_from.is_empty() {
        // The fork is a new thread with the source's conversation; a source
        // that is gone is an error, never a silent fresh start.
        let mut fork = params.clone();
        fork["threadId"] = json!(s.fork_from);
        fork["excludeTurns"] = json!(true);
        thread = s.request("thread/fork", fork).await?["thread"].clone();
        if !thread["id"].is_string() {
            return Err(WireError::lost());
        }
    } else if !s.resume.is_empty() {
        let mut resume = params.clone();
        resume["threadId"] = json!(s.resume);
        resume["excludeTurns"] = json!(true);
        thread = s.request("thread/resume", resume).await?["thread"].clone();
    }
    if !thread["id"].is_string() {
        params["ephemeral"] = json!(false);
        thread = s.request("thread/start", params).await?["thread"].clone();
    }
    s.session = thread["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| WireError::refusal("codex_missing_thread"))?
        .into();
    Ok(())
}
pub(crate) async fn job(
    s: &mut Session,
    prompt: &str,
    schema: Option<&Value>,
) -> Result<String, WireError> {
    let mut params = json!({"threadId":s.session,"input":[{"type":"text","text":prompt}],"sandboxPolicy":sandbox_policy(&s.spec)});
    if let Some(schema) = schema {
        params["outputSchema"] = schema.clone();
    }
    cwd(&s.spec, &mut params);
    let start = s.request("turn/start", params).await?;
    s.turn = start["turn"]["id"].as_str().unwrap_or("").into();
    if s.interrupted {
        s.send_interrupt().await?;
    }
    let mut report = None;
    loop {
        let m = s.receive(false).await?;
        if m.get("id").is_some() {
            dispatch(s, m).await?;
            continue;
        }
        let p = &m["params"];
        if p["threadId"].as_str().is_some_and(|id| id != s.session) {
            continue;
        }
        if !s.turn.is_empty() && p["turnId"] != s.turn && p["turn"]["id"] != s.turn {
            continue;
        }
        match m["method"].as_str() {
            Some("thread/tokenUsage/updated")
                if !s.turn.is_empty() && p["threadId"] == s.session && p["turnId"] == s.turn =>
            {
                s.meter.codex(&p["tokenUsage"])
            }
            Some("item/completed") if p["item"]["type"] == "agentMessage" => {
                if let Some(text) = p["item"]["text"].as_str() {
                    report = Some(text.to_owned());
                }
            }
            Some("turn/completed") => {
                if p["turn"]["status"] == "interrupted" {
                    return Err(WireError::interrupted());
                }
                if p["turn"]["status"] != "completed" {
                    return Err(turn_error(&p["turn"]["error"]));
                }
                if report.is_none() {
                    if let Some(items) = p["turn"]["items"].as_array() {
                        for item in items {
                            if item["type"] == "agentMessage" {
                                report = item["text"].as_str().map(str::to_owned);
                            }
                        }
                    }
                }
                s.turn.clear();
                return Ok(report.unwrap_or_default());
            }
            Some("error") if p["willRetry"] == false => return Err(turn_error(&p["error"])),
            _ => {}
        }
    }
}
fn turn_error(error: &Value) -> WireError {
    if error["message"] == "model refused" {
        WireError::refusal("backend_refused")
    } else if error["codexErrorInfo"] == "usageLimitExceeded"
        || error["codexErrorInfo"].get("usageLimitExceeded").is_some()
    {
        // The app-server names the usage limit but not when it resets.
        WireError::rate_limited("codex_rate_limited", None)
    } else {
        WireError::execution("codex_turn_failed")
    }
}
pub(crate) async fn dispatch(s: &mut Session, m: Value) -> Result<(), WireError> {
    let Some(method) = m["method"].as_str() else {
        return Ok(());
    };
    let Some(id) = m.get("id") else {
        return Ok(());
    };
    let kind = match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => "command",
        "item/fileChange/requestApproval" | "applyPatchApproval" => "file_change",
        "item/permissions/requestApproval" => "permissions",
        "mcpServer/elicitation/request"
            if m["params"]["mode"] == "form"
                && m["params"]["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                && m["params"]["requestedSchema"] == json!({"type":"object","properties":{}})
                && (m["params"]["_meta"]["tool_params"].is_null()
                    || m["params"]["_meta"]["tool_params"].is_object())
                && m["params"]["serverName"]
                    .as_str()
                    .is_some_and(|v| !v.is_empty())
                && m["params"]["message"].is_string() =>
        {
            "tool"
        }
        _ => {
            let message = format!("not supported by {}", s.options.client.title);
            return s
                .send(json!({"id":id,"error":{"code":-32601,"message":message}}))
                .await;
        }
    };
    let p = if m["params"].is_object() {
        m["params"].clone()
    } else {
        json!({})
    };
    let request_id = id
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_string());
    let decision = s.approve(describe(kind, &p, &request_id)).await?;
    s.send(json!({"id":id,"result":answer(method,kind,&p,decision)}))
        .await
}
/// The approval request for a Codex approval server request.
pub fn describe(kind: &str, p: &Value, id: &str) -> ApprovalRequest {
    let (summary, detail, cache) = match kind {
        "tool" => (
            p["message"].as_str().unwrap_or("Use an MCP tool").into(),
            p.clone(),
            String::new(),
        ),
        "command" => {
            let command = if let Some(words) = p["command"].as_array() {
                words
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                p["command"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("a command")
                    .into()
            };
            (
                format!("Run `{}`", command.chars().take(300).collect::<String>()),
                json!({"command":command,"cwd":p["cwd"],"reason":p["reason"]}),
                format!("command:{command}"),
            )
        }
        "file_change" => {
            let root = p["grantRoot"].as_str().unwrap_or("");
            (
                if root.is_empty() {
                    "Apply file changes".into()
                } else {
                    format!("Write files under {root}")
                },
                json!({"reason":p["reason"],"grant_root":p["grantRoot"],"changes":p["changes"]}),
                format!("files:{root}"),
            )
        }
        _ => (
            format!(
                "Grant extra permissions: {}",
                spaced_json(&p["permissions"])
                    .chars()
                    .take(300)
                    .collect::<String>()
            ),
            json!({"permissions":p["permissions"],"reason":p["reason"]}),
            String::new(),
        ),
    };
    ApprovalRequest {
        kind: kind.into(),
        summary,
        detail,
        backend_request_id: id.into(),
        cache_key: cache,
    }
}
/// The JSON-RPC result for an approval decision.
pub fn answer(method: &str, kind: &str, p: &Value, decision: ApprovalDecision) -> Value {
    use ApprovalDecision::*;
    if kind == "tool" && method == "mcpServer/elicitation/request" {
        // Do not turn an invocation approval into a persistent server/tool grant.
        return if decision == Deny {
            json!({"action":"decline","content":null,"_meta":null})
        } else {
            json!({"action":"accept","content":{},"_meta":null})
        };
    }
    if kind == "permissions" {
        return if decision == Deny {
            json!({"permissions":{}})
        } else {
            json!({"permissions":if p["permissions"].is_null(){json!({})}else{p["permissions"].clone()},"scope":if decision==Session{"session"}else{"turn"}})
        };
    }
    let choice = if ["execCommandApproval", "applyPatchApproval"].contains(&method) {
        match decision {
            Once => "approved",
            Session => "approved_for_session",
            Deny => "denied",
        }
    } else {
        match decision {
            Once => "accept",
            Session => "acceptForSession",
            Deny => "decline",
        }
    };
    json!({"decision":choice})
}

// Python-style JSON separators (", ", ": ") with ASCII escapes, kept stable
// because approval summaries are compared and cached.
fn spaced_json(value: &Value) -> String {
    match value {
        Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(k, v)| format!("{}: {}", spaced_json(&json!(k)), spaced_json(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(spaced_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => value
            .to_string()
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    c.to_string()
                } else {
                    let mut units = [0; 2];
                    c.encode_utf16(&mut units)
                        .iter()
                        .map(|n| format!("\\u{n:04x}"))
                        .collect::<String>()
                }
            })
            .collect(),
    }
}
