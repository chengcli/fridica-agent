//! Qoder CLI in daemon mode (`qoder --sdk`, protocol v2): the daemon opens one
//! session worker from `worker_args` and relays its frames, approvals included.
use crate::{
    session::{Session, WireError},
    ApprovalDecision, ApprovalRequest, Spec,
};
use serde_json::{json, Value};

/// The daemon protocol and SDK version this driver speaks.
const PROTOCOL: u64 = 2;
const SDK_VERSION: &str = "1.0.61";

/// The permission mode Qoder should report for this policy, in the CLI's
/// spelling. The wire reports the same mode in camelCase.
fn expected_mode(spec: &Spec) -> &'static str {
    let p = &spec.policy;
    if p.approvals == "auto" {
        "auto"
    } else if p.mode == "read-only" {
        "default"
    } else if p.mode == "full" && p.approvals == "never" {
        "bypass_permissions"
    } else if p.approvals == "untrusted" {
        "default"
    } else {
        "accept_edits"
    }
}
/// The `--settings` JSON: no memory and no plugins. Qoder has no switch for
/// hooks and no sandbox or network allowlist the driver can set.
fn settings() -> Value {
    json!({"autoMemoryEnabled":false,"enabledPlugins":{}})
}
/// The `qoder` command line: the daemon, which starts the session itself.
pub fn command() -> Vec<String> {
    vec!["qoder".into(), "--sdk".into()]
}
/// The session worker's arguments; `fork_from` copies that session into a new
/// one, `resume` continues a session, otherwise Qoder starts a session and
/// reports its own ID.
pub fn worker_args(spec: &Spec, resume: &str, fork_from: &str) -> Vec<String> {
    let p = &spec.policy;
    let mut allowed: Vec<String> = ["Read", "Glob", "Grep"].map(String::from).to_vec();
    let mut mode = "default";
    let tools = if p.mode == "read-only" {
        "Read,Glob,Grep"
    } else {
        if spec.confined {
            allowed = ["Bash", "Read", "Glob", "Grep"].map(String::from).to_vec();
        }
        mode = if p.approvals == "untrusted" {
            "default"
        } else {
            "accept_edits"
        };
        if p.mode == "full" && p.approvals == "never" {
            mode = "bypass_permissions";
        }
        "Bash,Read,Glob,Grep,Edit,Write"
    };
    if p.approvals == "auto" {
        mode = "auto";
    }
    for server in spec.mcp_servers.iter().filter(|s| s.auto_approve) {
        allowed.push(format!("mcp__{}__*", server.name));
    }
    let mut args = vec![
        "--print".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--setting-sources".into(),
        "".into(),
        "--settings".into(),
        settings().to_string(),
        "--strict-mcp-config".into(),
        "--mcp-config".into(),
        mcp_config(spec),
        "--permission-mode".into(),
        mode.into(),
        "--tools".into(),
        tools.into(),
        "--append-system-prompt".into(),
        spec.instructions.clone(),
        "--disable-builtin-skills".into(),
    ];
    for rule in allowed {
        args.extend(["--allowed-tools".into(), rule]);
    }
    // Without a prompt tool a headless run denies whatever needs asking.
    if p.approvals != "never" {
        args.extend(["--permission-prompt-tool".into(), "stdio".into()]);
    }
    if !fork_from.is_empty() {
        args.extend(["--resume".into(), fork_from.into(), "--fork-session".into()]);
    } else if !resume.is_empty() {
        args.extend(["--resume".into(), resume.into()]);
    }
    if !spec.model.is_empty() {
        args.extend(["--model".into(), spec.model.clone()]);
    }
    if !spec.reasoning_effort.is_empty() {
        args.extend(["--reasoning-effort".into(), spec.reasoning_effort.clone()]);
    }
    args
}
/// One daemon request and its response frame; frames that arrive meanwhile wait
/// for the turn.
async fn call(s: &mut Session, method: &str, params: Value) -> Result<Value, WireError> {
    let id = s.next_id();
    let request_id = s.request_id(id);
    let mut request = json!({"type": format!("daemon.{method}")});
    if let (Some(request), Some(params)) = (request.as_object_mut(), params.as_object()) {
        request.extend(params.clone());
    }
    s.send(json!({"type":"control_request","request_id":request_id,"request":request}))
        .await?;
    let frame = s.response(&request_id).await?;
    if frame["response"]["subtype"] == "error" {
        // The session a resume or fork names is no longer on disk.
        if frame["response"]["code"] == "CHAT_SESSION_HISTORY_MISSING" {
            return Err(WireError::lost());
        }
        return Err(WireError::execution("qoder_daemon_request_failed"));
    }
    Ok(frame)
}
pub(crate) async fn handshake(s: &mut Session) -> Result<(), WireError> {
    let params = json!({
        "daemon_protocol_version": PROTOCOL,
        "sdk_version": SDK_VERSION,
        "capabilities": ["multi_session_v2"],
        "business": {"product": s.options.client.name, "version": s.options.client.version},
        "auth": {"type": "qodercli"},
    });
    call(s, "initialize", params).await?;
    let authenticated = call(s, "authenticate", json!({})).await?;
    if authenticated["response"]["response"]["authenticated"] != true {
        return Err(WireError::refusal("qoder_not_authenticated"));
    }
    let mut params = json!({"worker_args": worker_args(&s.spec, &s.resume, &s.fork_from)});
    if !s.spec.cwd.starts_with("~") {
        params["cwd"] = json!(s.spec.cwd);
    }
    let opened = call(s, "open_session", params).await?;
    let Some(session) = opened["session_id"].as_str().filter(|id| !id.is_empty()) else {
        return Err(WireError::execution("qoder_session_unavailable"));
    };
    s.session = session.into();
    // The session answers nothing until it is initialized.
    let id = s.next_id();
    let request_id = s.request_id(id);
    s.send(json!({"type":"control_request","session_id":s.session,"request_id":request_id,"request":{"type":"initialize","subtype":"initialize"}})).await
}
pub(crate) async fn job(s: &mut Session, prompt: &str) -> Result<String, WireError> {
    s.send(
        json!({"type":"user","session_id":s.session,"message":{"role":"user","content":[{"type":"text","text":prompt}]},"parent_tool_use_id":null}),
    )
    .await?;
    s.in_turn = true;
    if s.interrupted {
        s.send_interrupt().await?;
    }
    // A usage limit: Qoder says so in an assistant message with error
    // "rate_limit" and ends the turn with an error result carrying a quota
    // code. It gives no reset time.
    let mut limited = false;
    loop {
        // A turn that ends without a result after the limit was hit (the
        // stream closes, the CLI exits) is still the limit, not a failure to
        // retry at once.
        let m = match s.receive(false).await {
            Ok(m) => m,
            Err(e)
                if limited
                    && !matches!(
                        e.kind,
                        crate::Failure::Interrupted | crate::Failure::Cancelled
                    ) =>
            {
                return Err(WireError::rate_limited("qoder_rate_limited", None));
            }
            Err(e) => return Err(e),
        };
        let kind = m["type"].as_str().unwrap_or("");
        if kind == "assistant" && m["error"] == "rate_limit" {
            limited = true;
        }
        if ["system", "result"].contains(&kind) {
            if let Some(id) = m["session_id"].as_str() {
                s.session = id.into();
            }
        }
        if kind == "system" && m["subtype"] == "init" {
            if let Some(actual) = m["permissionMode"].as_str().filter(|s| !s.is_empty()) {
                let expected = expected_mode(&s.spec);
                if normalized(actual) != normalized(expected) {
                    s.notice(json!({"code":"qoder_permission_mode_fallback","expected":expected,"actual":actual.chars().take(64).collect::<String>()})).await?;
                }
            }
        }
        match kind {
            "control_request" => control(s, m).await?,
            "result" => {
                s.in_turn = false;
                let failed = m["is_error"].as_bool() == Some(true)
                    || m["subtype"].as_str().is_some_and(|s| s != "success");
                if failed {
                    if quota(&m["error_code"]) {
                        limited = true;
                    }
                    return Err(if s.interrupted {
                        WireError::interrupted()
                    } else if limited {
                        WireError::rate_limited("qoder_rate_limited", None)
                    } else {
                        WireError::execution("qoder_job_failed")
                    });
                }
                return Ok(m["result"].as_str().unwrap_or("").into());
            }
            _ => {}
        }
    }
}
/// The approval request for a `can_use_tool` control request.
fn describe(r: &Value, id: &Value) -> (ApprovalRequest, Value) {
    let tool = r["tool_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let input = if r["input"].is_object() {
        r["input"].clone()
    } else if r["tool_input"].is_object() {
        r["tool_input"].clone()
    } else {
        json!({})
    };
    let target = ["command", "file_path", "path"]
        .into_iter()
        .find_map(|k| input[k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("");
    let request = ApprovalRequest {
        kind: if tool == "Bash" { "command" } else { "tool" }.into(),
        summary: if target.is_empty() {
            format!("Use {tool}")
        } else {
            format!("{tool}: {}", target.chars().take(300).collect::<String>())
        },
        detail: json!({"tool":tool,"input":input,"reason":r.get("description").filter(|v|!v.is_null()).unwrap_or(&r["decision_reason"])}),
        backend_request_id: id
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| id.to_string()),
        cache_key: if target.is_empty() {
            String::new()
        } else {
            format!("{tool}:{target}")
        },
    };
    (request, input)
}
async fn control(s: &mut Session, m: Value) -> Result<(), WireError> {
    let r = &m["request"];
    let id = &m["request_id"];
    let subtype = r["subtype"]
        .as_str()
        .or_else(|| r["type"].as_str())
        .unwrap_or("");
    let response = if !matches!(subtype, "can_use_tool" | "permission_response") {
        let error = format!("not supported by {}", s.options.client.title);
        json!({"subtype":"error","request_id":id,"code":"METHOD_NOT_FOUND","error":error,"retryable":false})
    } else {
        let (request, input) = describe(r, id);
        let decision = s.approve(request).await?;
        let mut allow = if decision == ApprovalDecision::Deny {
            json!({"behavior":"deny","message":"The owner declined this action; continue without it."})
        } else {
            json!({"behavior":"allow","updatedInput":input})
        };
        if let Some(tool_use_id) = r.get("tool_use_id").filter(|v| !v.is_null()) {
            allow["toolUseID"] = tool_use_id.clone();
        }
        json!({"subtype":"success","request_id":id,"response":allow})
    };
    let mut frame = json!({"type":"control_response","response":response});
    if let Some(session) = m["session_id"].as_str().filter(|s| !s.is_empty()) {
        frame["session_id"] = json!(session);
    }
    s.send(frame).await
}
/// The permission mode as one spelling, so the CLI's `accept_edits` and the
/// wire's `acceptEdits` compare equal.
fn normalized(mode: &str) -> String {
    mode.chars()
        .filter(|c| *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}
/// Whether a Result `error_code` means the account's usage limit stopped the
/// turn: daily limit, quota, trial, free, Credits and billing-group limits.
fn quota(code: &Value) -> bool {
    let code = code
        .as_i64()
        .or_else(|| code.as_str().and_then(|s| s.parse().ok()));
    matches!(code, Some(110 | 113..=119 | 122))
}
/// Qoder starts each server with the CLI process environment and documents no
/// variable expansion for MCP `env`, so only names the host already exported
/// reach a server.
fn mcp_config(spec: &Spec) -> String {
    let servers: serde_json::Map<String, Value> = spec
        .mcp_servers
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                json!({"type":"stdio", "command":s.command, "args":s.args}),
            )
        })
        .collect();
    json!({"mcpServers":servers}).to_string()
}
