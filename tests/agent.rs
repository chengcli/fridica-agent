//! The agent against a scripted in-memory backend: no processes, no network.
use fridica_agent::*;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

/// Replies to each message the driver writes with scripted lines.
type Script = Arc<dyn Fn(&Value) -> Vec<Value> + Send + Sync>;
struct Scripted {
    stdin: Option<DuplexStream>,
    stdout: Option<DuplexStream>,
    stderr: Option<DuplexStream>,
}
impl Scripted {
    fn start(script: Script) -> Self {
        let (stdin, mut input) = duplex(1 << 20);
        let (mut output, stdout) = duplex(1 << 20);
        let (_, stderr) = duplex(64);
        tokio::spawn(async move {
            let (read, _) = tokio::io::split(&mut input);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let message: Value = serde_json::from_str(&line).unwrap();
                for reply in script(&message) {
                    // `"__eof"` closes the output, as when the CLI exits.
                    if reply == json!("__eof") {
                        return;
                    }
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    output.write_all(&bytes).await.unwrap();
                }
            }
        });
        Self {
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr: Some(stderr),
        }
    }
}
impl Child for Scripted {
    fn take_stdin(&mut self) -> Option<Stdin> {
        self.stdin.take().map(|s| Box::new(s) as Stdin)
    }
    fn take_stdout(&mut self) -> Option<fridica_agent::Output> {
        self.stdout
            .take()
            .map(|s| Box::new(s) as fridica_agent::Output)
    }
    fn take_stderr(&mut self) -> Option<fridica_agent::Output> {
        self.stderr
            .take()
            .map(|s| Box::new(s) as fridica_agent::Output)
    }
    fn try_exit(&mut self) -> io::Result<Option<i32>> {
        Ok(None)
    }
    fn eof_status(&mut self, _: Duration) -> BoxFuture<'_, io::Result<Option<i32>>> {
        Box::pin(async { Ok(Some(0)) })
    }
    fn terminate(&mut self, _: Duration) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}
struct Launch {
    script: Script,
    commands: Mutex<Vec<Vec<String>>>,
}
impl Launcher for Launch {
    fn launch(&self, command: Vec<String>) -> Result<Box<dyn Child>, LaunchError> {
        self.commands.lock().unwrap().push(command);
        Ok(Box::new(Scripted::start(self.script.clone())))
    }
}
struct Ids;
impl SessionIds for Ids {
    fn new_session_id(&self) -> String {
        "00000000-0000-4000-8000-000000000001".into()
    }
}
struct Decide(ApprovalDecision, Mutex<Vec<ApprovalRequest>>);
impl Approver for Decide {
    fn request(&self, request: ApprovalRequest) -> BoxFuture<'_, ApprovalDecision> {
        self.1.lock().unwrap().push(request);
        Box::pin(async move { self.0 })
    }
}
#[derive(Default)]
struct Log(Mutex<Vec<Value>>);
impl Recorder for Log {
    fn record(&self, _: Value, event: Value) -> BoxFuture<'_, Result<(), Error>> {
        self.0.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }
}
fn spec(backend: Backend) -> Spec {
    Spec {
        backend,
        instructions: "Be brief.".into(),
        model: String::new(),
        reasoning_effort: String::new(),
        cwd: "/work".into(),
        policy: Policy {
            mode: "write".into(),
            approvals: "on-request".into(),
            network: vec![],
            claude_prompts: "host".into(),
        },
        confined: false,
        forbid_mcp: false,
        mcp_servers: vec![],
        job_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(5),
        approval_timeout: Duration::from_secs(5),
    }
}
fn turn(prompt: &str, approver: Arc<dyn Approver>, output: Option<OutputFormat>) -> Turn {
    Turn {
        prompt: prompt.into(),
        resume: String::new(),
        fork_from: String::new(),
        context: json!({"job":"j1"}),
        approver,
        output,
    }
}
fn json_answer() -> OutputFormat {
    OutputFormat {
        schema: json!({"type":"object"}),
        note: "Answer in JSON.".into(),
        repair: "Return only the JSON.".into(),
        accept: Arc::new(|text| serde_json::from_str::<Value>(text).is_ok_and(|v| v.is_object())),
    }
}

/// A Claude backend that asks to run `ls` once, then answers each prompt in turn.
fn claude(answers: Vec<&'static str>) -> Script {
    let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
    let asked = Arc::new(Mutex::new(false));
    Arc::new(move |m| {
        let result = |text: &str| json!({"type":"result","session_id":"claude-1","is_error":false,"result":text,"usage":{"input_tokens":10,"output_tokens":3}});
        match m["type"].as_str() {
            Some("user") if !std::mem::replace(&mut *asked.lock().unwrap(), true) => vec![
                json!({"type":"system","subtype":"init","session_id":"claude-1","permissionMode":"acceptEdits"}),
                json!({"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}),
            ],
            Some("user") => vec![result(answers.lock().unwrap().pop_front().unwrap())],
            Some("control_response") => vec![result(answers.lock().unwrap().pop_front().unwrap())],
            _ => vec![],
        }
    })
}

#[tokio::test]
async fn claude_turn_asks_for_approval_and_repairs_an_unstructured_answer() {
    let launch = Arc::new(Launch {
        script: claude(vec!["Done, I listed the files.", "{\"files\":2}"]),
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Claude),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Once, Mutex::new(vec![])));
    let reply = agent
        .run(turn(
            "List the files.",
            approver.clone(),
            Some(json_answer()),
        ))
        .await
        .unwrap();
    assert_eq!(reply.text, "{\"files\":2}");
    assert_eq!(reply.usage.unwrap().total(), 26);
    assert!(reply.accepted);
    assert_eq!(reply.backend_session_id, "claude-1");
    let requests = approver.1.lock().unwrap().clone();
    assert_eq!(
        (requests[0].kind.as_str(), requests[0].summary.as_str()),
        ("command", "Bash: ls")
    );
    // A new session with the generated ID; the note is appended for Claude.
    let command = launch.commands.lock().unwrap()[0].clone();
    assert!(command
        .windows(2)
        .any(|w| w == ["--session-id", "00000000-0000-4000-8000-000000000001"]));
    let sent: Vec<_> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["direction"] == "send_intent")
        .map(|e| e["message"].clone())
        .collect();
    assert_eq!(
        sent[1]["message"]["content"][0]["text"],
        "List the files.\n\nAnswer in JSON."
    );
    assert_eq!(sent[0]["request_id"], "fridica-agent-1");
    assert_eq!(sent[2]["response"]["response"]["behavior"], "allow");
    assert_eq!(
        sent[3]["message"]["content"][0]["text"],
        "Return only the JSON."
    );
    agent.close().await.unwrap();
    assert!(!agent.alive());
}

/// A successful daemon response for `id`.
fn daemon_ok(id: &Value, response: Value) -> Value {
    json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":response}})
}
/// The daemon's `open_session` reply: the session ID is on the frame itself.
fn daemon_session(id: &Value, session: &str) -> Value {
    json!({"type":"control_response","session_id":session,"response":{"subtype":"success","request_id":id}})
}
/// A daemon request the daemon refuses.
fn daemon_error(id: &Value, code: &str) -> Value {
    json!({"type":"control_response","response":{"subtype":"error","request_id":id,"code":code,"error":"refused","retryable":false}})
}
/// A Qoder daemon that opens the session `qoder-1`, then runs `turn` on it.
fn qoder_daemon(turn: impl Fn(&Value) -> Vec<Value> + Send + Sync + 'static) -> Script {
    Arc::new(move |m| match m["request"]["type"].as_str() {
        Some("daemon.initialize") => vec![daemon_ok(
            &m["request_id"],
            json!({"daemon_protocol_version":2,"daemon_version":"1.1.108","capabilities":["multi_session_v2"]}),
        )],
        Some("daemon.authenticate") => {
            vec![daemon_ok(&m["request_id"], json!({"authenticated":true}))]
        }
        Some("daemon.open_session") => vec![daemon_session(&m["request_id"], "qoder-1")],
        _ => turn(m),
    })
}

/// A Qoder session that asks to run `ls` once, then answers each prompt in turn.
fn qoder(answers: Vec<&'static str>) -> Script {
    let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
    let asked = Arc::new(Mutex::new(false));
    qoder_daemon(move |m| {
        let result = |text: &str| json!({"type":"result","subtype":"success","session_id":"qoder-1","is_error":false,"result":text});
        match m["type"].as_str() {
            Some("user") if !std::mem::replace(&mut *asked.lock().unwrap(), true) => vec![
                json!({"type":"system","subtype":"init","session_id":"qoder-1","permissionMode":"acceptEdits"}),
                json!({"type":"control_request","session_id":"qoder-1","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"t1","input":{"command":"ls"}}}),
            ],
            Some("user") => vec![result(answers.lock().unwrap().pop_front().unwrap())],
            Some("control_response") => vec![result(answers.lock().unwrap().pop_front().unwrap())],
            _ => vec![],
        }
    })
}
/// The worker arguments of the `open_session` request the driver sent.
fn worker_args(sent: &[Value]) -> Vec<String> {
    let open = sent
        .iter()
        .find(|m| m["request"]["type"] == "daemon.open_session")
        .unwrap();
    open["request"]["worker_args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn qoder_turn_asks_for_approval_and_repairs_an_unstructured_answer() {
    let launch = Arc::new(Launch {
        script: qoder(vec!["Done, I listed the files.", "{\"files\":2}"]),
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Qoder),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Once, Mutex::new(vec![])));
    let reply = agent
        .run(turn(
            "List the files.",
            approver.clone(),
            Some(json_answer()),
        ))
        .await
        .unwrap();
    assert_eq!(reply.text, "{\"files\":2}");
    assert!(reply.accepted);
    // Qoder names the session itself; the note is appended for Qoder too.
    assert_eq!(reply.backend_session_id, "qoder-1");
    let requests = approver.1.lock().unwrap().clone();
    assert_eq!(
        (requests[0].kind.as_str(), requests[0].summary.as_str()),
        ("command", "Bash: ls")
    );
    let command = launch.commands.lock().unwrap()[0].clone();
    assert_eq!(command, ["qoder", "--sdk"]);
    let sent: Vec<_> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["direction"] == "send_intent")
        .map(|e| e["message"].clone())
        .collect();
    assert_eq!(sent[0]["request"]["type"], "daemon.initialize");
    assert_eq!(sent[1]["request"]["type"], "daemon.authenticate");
    assert_eq!(sent[2]["request"]["cwd"], "/work");
    let worker = worker_args(&sent);
    assert!(worker
        .windows(2)
        .any(|w| w == ["--permission-mode", "accept_edits"]));
    assert!(worker
        .windows(2)
        .any(|w| w == ["--permission-prompt-tool", "stdio"]));
    assert!(!worker.iter().any(|w| w == "--session-id"));
    // The session is initialized before the first prompt.
    assert_eq!(sent[3]["request"]["type"], "initialize");
    assert_eq!(sent[3]["session_id"], "qoder-1");
    assert_eq!(sent[4]["session_id"], "qoder-1");
    assert_eq!(
        sent[4]["message"]["content"][0]["text"],
        "List the files.\n\nAnswer in JSON."
    );
    assert_eq!(sent[5]["session_id"], "qoder-1");
    assert_eq!(sent[5]["response"]["response"]["behavior"], "allow");
    assert_eq!(sent[5]["response"]["response"]["toolUseID"], "t1");
    assert_eq!(
        sent[5]["response"]["response"]["updatedInput"],
        json!({"command":"ls"})
    );
    assert_eq!(
        sent[6]["message"]["content"][0]["text"],
        "Return only the JSON."
    );
    // The wire's camelCase mode is the mode the CLI was asked for.
    assert!(!log
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|e| e["notice"]["code"] == "qoder_permission_mode_fallback"));
    agent.close().await.unwrap();
    assert!(!agent.alive());
}

#[tokio::test]
async fn a_qoder_fork_resumes_the_source_with_fork_session() {
    let launch = Arc::new(Launch {
        script: qoder(vec!["Forked.", "{\"ok\":true}"]),
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Qoder),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Once, Mutex::new(vec![])));
    let mut t = turn("Continue.", approver, Some(json_answer()));
    t.fork_from = "qoder-src".into();
    let reply = agent.run(t).await.unwrap();
    assert_eq!(reply.backend_session_id, "qoder-1");
    let sent: Vec<_> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["direction"] == "send_intent")
        .map(|e| e["message"].clone())
        .collect();
    let worker = worker_args(&sent);
    assert!(
        worker
            .windows(3)
            .any(|w| w == ["--resume", "qoder-src", "--fork-session"]),
        "{worker:?}"
    );
    agent.close().await.unwrap();
}

#[tokio::test]
async fn a_qoder_session_the_daemon_no_longer_has_is_replaced_or_refused() {
    let lost: Script = Arc::new(|m| match m["request"]["type"].as_str() {
        Some("daemon.initialize") => vec![daemon_ok(&m["request_id"], json!({}))],
        Some("daemon.authenticate") => {
            vec![daemon_ok(&m["request_id"], json!({"authenticated":true}))]
        }
        Some("daemon.open_session") => {
            vec![daemon_error(
                &m["request_id"],
                "CHAT_SESSION_HISTORY_MISSING",
            )]
        }
        _ => vec![],
    });
    let launch = Arc::new(Launch {
        script: lost,
        commands: Mutex::new(vec![]),
    });
    let agent = Agent::new(
        spec(Backend::Qoder),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        Arc::new(Log::default()),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
    // A fork never starts fresh.
    let mut t = turn("Continue.", approver.clone(), None);
    t.fork_from = "qoder-src".into();
    let error = agent.run(t).await.unwrap_err();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (Failure::Execution, "fork_source_missing")
    );
    assert_eq!(launch.commands.lock().unwrap().len(), 1);
    // A resume runs once in a fresh session; the daemon refuses that one too.
    let mut t = turn("Continue.", approver, None);
    t.resume = "qoder-src".into();
    let error = agent.run(t).await.unwrap_err();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (Failure::Execution, "backend_session_unavailable")
    );
    assert_eq!(launch.commands.lock().unwrap().len(), 3);
    agent.close().await.unwrap();
}

#[tokio::test]
async fn a_qoder_permission_mode_fallback_is_recorded_as_a_notice() {
    let script = qoder_daemon(|m| match m["type"].as_str() {
        Some("user") => vec![
            json!({"type":"system","subtype":"init","session_id":"qoder-1","permissionMode":"default"}),
            json!({"type":"result","subtype":"success","session_id":"qoder-1","is_error":false,"result":"done"}),
        ],
        _ => vec![],
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Qoder),
        Options::default(),
        Arc::new(Launch {
            script,
            commands: Mutex::new(vec![]),
        }),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
    assert_eq!(
        agent.run(turn("Go.", approver, None)).await.unwrap().text,
        "done"
    );
    let recorded = log.0.lock().unwrap().clone();
    let notice = recorded
        .iter()
        .find(|e| e["direction"] == "notice")
        .unwrap();
    assert_eq!(
        (
            notice["notice"]["code"].as_str(),
            notice["notice"]["actual"].as_str()
        ),
        (Some("qoder_permission_mode_fallback"), Some("default"))
    );
    agent.close().await.unwrap();
}

/// A Codex app-server that answers initialize, thread/start and turn/start.
fn codex(text: &'static str) -> Script {
    Arc::new(move |m| {
        let id = m["id"].clone();
        match m["method"].as_str() {
            Some("initialize") => vec![json!({"id":id,"result":{}})],
            Some("thread/start") => vec![json!({"id":id,"result":{"thread":{"id":"thread-1"}}})],
            Some("turn/start") => vec![
                json!({"id":id,"result":{"turn":{"id":"turn-1"}}}),
                json!({"method":"thread/tokenUsage/updated","params":{"threadId":"thread-1","turnId":"old","tokenUsage":{"total":{"inputTokens":500,"outputTokens":2},"last":{"inputTokens":500,"outputTokens":2}}}}),
                json!({"method":"thread/tokenUsage/updated","params":{"threadId":"thread-1","turnId":"turn-1","tokenUsage":{"total":{"inputTokens":600,"outputTokens":5},"last":{"inputTokens":100,"cachedInputTokens":60,"outputTokens":3}}}}),
                json!({"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"type":"agentMessage","text":text}}}),
                json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}),
            ],
            _ => vec![],
        }
    })
}

#[tokio::test]
async fn codex_turn_starts_a_thread_and_sends_the_output_schema() {
    let launch = Arc::new(Launch {
        script: codex("{\"ok\":true}"),
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let options = Options {
        disabled_mcp_servers: vec!["me".into()],
        ..Options::default()
    };
    let agent = Agent::new(
        spec(Backend::Codex),
        options,
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
    let reply = agent
        .run(turn("Check.", approver, Some(json_answer())))
        .await
        .unwrap();
    assert_eq!(reply.usage.unwrap().total(), 103);
    assert_eq!(
        (
            reply.text.as_str(),
            reply.accepted,
            reply.backend_session_id.as_str()
        ),
        ("{\"ok\":true}", true, "thread-1")
    );
    let command = launch.commands.lock().unwrap()[0].clone();
    assert_eq!(&command[..2], ["codex", "app-server"]);
    assert!(command.contains(&"mcp_servers.me.enabled=false".to_string()));
    let sent: Vec<_> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["direction"] == "send_intent")
        .map(|e| e["message"].clone())
        .collect();
    assert_eq!(sent[0]["params"]["clientInfo"]["name"], "fridica-agent");
    let start = sent.iter().find(|m| m["method"] == "thread/start").unwrap();
    assert_eq!(
        (
            start["params"]["cwd"].clone(),
            start["params"]["developerInstructions"].clone()
        ),
        (json!("/work"), json!("Be brief."))
    );
    let turn = sent.iter().find(|m| m["method"] == "turn/start").unwrap();
    assert_eq!(turn["params"]["outputSchema"], json!({"type":"object"}));
    agent.close().await.unwrap();
}

#[tokio::test]
async fn invalid_settings_are_refused() {
    let launch = Arc::new(Launch {
        script: codex("x"),
        commands: Mutex::new(vec![]),
    });
    let mut bad = spec(Backend::Codex);
    bad.job_timeout = Duration::ZERO;
    let error = Agent::new(
        bad,
        Options::default(),
        launch,
        Arc::new(Ids),
        Arc::new(DiscardWire),
    )
    .err()
    .unwrap();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (Failure::Refusal, "invalid_backend_configuration")
    );
}

#[tokio::test]
async fn a_claude_fork_resumes_the_source_with_fork_session() {
    let launch = Arc::new(Launch {
        script: claude(vec!["Forked.", "{\"ok\":true}"]),
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Claude),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Once, Mutex::new(vec![])));
    let mut t = turn("Continue.", approver, Some(json_answer()));
    t.fork_from = "claude-src".into();
    let reply = agent.run(t).await.unwrap();
    // The fork gets the ID the backend reports, not the source's.
    assert_eq!(reply.backend_session_id, "claude-1");
    let command = launch.commands.lock().unwrap()[0].clone();
    assert!(
        command
            .windows(3)
            .any(|w| w == ["--resume", "claude-src", "--fork-session"]),
        "{command:?}"
    );
    assert!(!command.contains(&"--session-id".to_string()));
    let start = log.0.lock().unwrap()[0].clone();
    assert_eq!(
        (
            start["direction"].clone(),
            start["resume"].clone(),
            start["fork_from"].clone()
        ),
        (json!("start"), json!(""), json!("claude-src"))
    );
    agent.close().await.unwrap();
}

/// A Codex app-server whose thread/fork answers with `fork`: a new thread,
/// or an error naming the missing source.
fn codex_forking(fork: Value) -> Script {
    Arc::new(move |m| {
        let id = m["id"].clone();
        match m["method"].as_str() {
            Some("initialize") => vec![json!({"id":id,"result":{}})],
            Some("thread/start") => vec![json!({"id":id,"result":{"thread":{"id":"thread-1"}}})],
            Some("thread/fork") => {
                let mut reply = fork.clone();
                reply["id"] = id;
                vec![reply]
            }
            Some("turn/start") => vec![
                json!({"id":id,"result":{"turn":{"id":"turn-1"}}}),
                json!({"method":"item/completed","params":{"threadId":"thread-2","turnId":"turn-1","item":{"type":"agentMessage","text":"{\"ok\":true}"}}}),
                json!({"method":"turn/completed","params":{"threadId":"thread-2","turn":{"id":"turn-1","status":"completed"}}}),
            ],
            _ => vec![],
        }
    })
}

#[tokio::test]
async fn a_codex_fork_calls_thread_fork_and_reports_the_new_thread() {
    let launch = Arc::new(Launch {
        script: codex_forking(json!({"result":{"thread":{"id":"thread-2"}}})),
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Codex),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
    let mut t = turn("Continue.", approver, Some(json_answer()));
    t.fork_from = "thread-src".into();
    let reply = agent.run(t).await.unwrap();
    assert_eq!(reply.backend_session_id, "thread-2");
    let sent: Vec<_> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["direction"] == "send_intent")
        .map(|e| e["message"].clone())
        .collect();
    let fork = sent.iter().find(|m| m["method"] == "thread/fork").unwrap();
    assert_eq!(fork["params"]["threadId"], "thread-src");
    assert_eq!(fork["params"]["cwd"], "/work");
    assert_eq!(fork["params"]["excludeTurns"], true);
    assert!(!sent
        .iter()
        .any(|m| m["method"] == "thread/start" || m["method"] == "thread/resume"));
    agent.close().await.unwrap();
}

#[tokio::test]
async fn a_fork_whose_source_is_gone_fails_instead_of_starting_fresh() {
    let launch = Arc::new(Launch {
        script: codex_forking(
            json!({"error":{"code":-32600,"message":"no rollout found for thread id thread-src"}}),
        ),
        commands: Mutex::new(vec![]),
    });
    let agent = Agent::new(
        spec(Backend::Codex),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        Arc::new(Log::default()),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
    let mut t = turn("Continue.", approver.clone(), Some(json_answer()));
    t.fork_from = "thread-src".into();
    let error = agent.run(t).await.unwrap_err();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (Failure::Execution, "fork_source_missing")
    );
    // One launch only: no silent retry in a fresh session.
    assert_eq!(launch.commands.lock().unwrap().len(), 1);
    assert!(!agent.alive());
    // Forking and resuming at once is contradictory.
    let mut t = turn("Continue.", approver, None);
    t.fork_from = "thread-src".into();
    t.resume = "thread-1".into();
    let error = agent.run(t).await.unwrap_err();
    assert_eq!(
        (error.kind, error.code.as_str()),
        (Failure::Refusal, "fork_with_resume")
    );
    agent.close().await.unwrap();
}

/// A Codex resume asks for the thread without its turns: only the id is used,
/// and a long conversation would not fit on one line.
#[tokio::test]
async fn a_codex_resume_continues_the_thread_without_its_history() {
    let script: Script = Arc::new(|m| {
        let id = m["id"].clone();
        match m["method"].as_str() {
            Some("initialize") => vec![json!({"id":id,"result":{}})],
            Some("thread/resume") => vec![json!({"id":id,"result":{"thread":{"id":"thread-1"}}})],
            Some("turn/start") => vec![
                json!({"id":id,"result":{"turn":{"id":"turn-1"}}}),
                json!({"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"type":"agentMessage","text":"{\"ok\":true}"}}}),
                json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}),
            ],
            _ => vec![],
        }
    });
    let launch = Arc::new(Launch {
        script,
        commands: Mutex::new(vec![]),
    });
    let log = Arc::new(Log::default());
    let agent = Agent::new(
        spec(Backend::Codex),
        Options::default(),
        launch.clone(),
        Arc::new(Ids),
        log.clone(),
    )
    .unwrap();
    let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
    let mut t = turn("Continue.", approver, Some(json_answer()));
    t.resume = "thread-1".into();
    let reply = agent.run(t).await.unwrap();
    assert_eq!(reply.backend_session_id, "thread-1");
    let sent: Vec<_> = log
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e["direction"] == "send_intent")
        .map(|e| e["message"].clone())
        .collect();
    let resume = sent
        .iter()
        .find(|m| m["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resume["params"]["threadId"], "thread-1");
    assert_eq!(resume["params"]["excludeTurns"], true);
    assert!(!sent.iter().any(|m| m["method"] == "thread/start"));
    agent.close().await.unwrap();
}

/// A usage limit is a `RateLimited` failure with its reset time when the
/// backend gives one, for Claude (rate_limit_event + 429 result) and Codex
/// (usageLimitExceeded), and is not confused with an ordinary failure.
#[tokio::test]
async fn usage_limits_are_rate_limited_failures() {
    let limited: Script = Arc::new(|m| match m["type"].as_str() {
        Some("user") => vec![
            json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","utilization":0.99,"resetsAt":1790973000u64}}),
            json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1790973000u64}}),
            json!({"type":"assistant","error":"rate_limit","message":{"content":[]}}),
            json!({"type":"result","session_id":"claude-1","is_error":true,"api_error_status":429,"result":"You've hit your session limit"}),
        ],
        _ => vec![],
    });
    // The limit hit, then the CLI exits without a result message.
    let cut_off: Script = Arc::new(|m| match m["type"].as_str() {
        Some("user") => vec![
            json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1790973000.5}}),
            json!("__eof"),
        ],
        _ => vec![],
    });
    let failing: Script = Arc::new(|m| match m["type"].as_str() {
        Some("user") => {
            vec![json!({"type":"result","session_id":"claude-1","is_error":true,"result":"boom"})]
        }
        _ => vec![],
    });
    let codex_limited: Script = Arc::new(|m| {
        let id = m["id"].clone();
        match m["method"].as_str() {
            Some("initialize") => vec![json!({"id":id,"result":{}})],
            Some("thread/start") => vec![json!({"id":id,"result":{"thread":{"id":"thread-1"}}})],
            Some("turn/start") => vec![
                json!({"id":id,"result":{"turn":{"id":"turn-1"}}}),
                json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"failed","error":{"message":"usage limit","codexErrorInfo":"usageLimitExceeded"}}}}),
            ],
            _ => vec![],
        }
    });
    let qoder_limited = qoder_daemon(|m| match m["type"].as_str() {
        Some("user") => vec![
            json!({"type":"assistant","error":"rate_limit","message":{"content":[]}}),
            json!({"type":"result","subtype":"error_during_execution","session_id":"qoder-1","is_error":true,"error_code":110,"errors":["Daily usage limit reached"]}),
        ],
        _ => vec![],
    });
    let qoder_failing = qoder_daemon(|m| match m["type"].as_str() {
        Some("user") => vec![
            json!({"type":"result","subtype":"error_during_execution","session_id":"qoder-1","is_error":true,"error_code":500,"errors":["boom"]}),
        ],
        _ => vec![],
    });
    for (backend, script, kind, code) in [
        (
            Backend::Claude,
            limited,
            Failure::RateLimited {
                retry_at: Some(1790973000),
            },
            "claude_rate_limited",
        ),
        (
            Backend::Claude,
            cut_off,
            Failure::RateLimited {
                retry_at: Some(1790973000),
            },
            "claude_rate_limited",
        ),
        (
            Backend::Claude,
            failing,
            Failure::Execution,
            "claude_job_failed",
        ),
        (
            Backend::Codex,
            codex_limited,
            Failure::RateLimited { retry_at: None },
            "codex_rate_limited",
        ),
        (
            Backend::Qoder,
            qoder_limited,
            Failure::RateLimited { retry_at: None },
            "qoder_rate_limited",
        ),
        (
            Backend::Qoder,
            qoder_failing,
            Failure::Execution,
            "qoder_job_failed",
        ),
    ] {
        let agent = Agent::new(
            spec(backend),
            Options::default(),
            Arc::new(Launch {
                script,
                commands: Mutex::new(vec![]),
            }),
            Arc::new(Ids),
            Arc::new(Log::default()),
        )
        .unwrap();
        let approver = Arc::new(Decide(ApprovalDecision::Deny, Mutex::new(vec![])));
        let error = agent.run(turn("Go.", approver, None)).await.err().unwrap();
        assert_eq!((error.kind, error.code.as_str()), (kind, code));
        let _ = agent.close().await;
    }
}

#[cfg(feature = "scholar")]
#[test]
fn scholar_metadata_is_read_only_and_optional_tools_follow_worker_policy() {
    use fridica_agent::scholar::{scholar, Options};

    let mut policy = spec(Backend::Codex).policy;
    let command = "/opt/bin/fridica-scholar-mcp";
    let server = scholar(command, &policy, Options::default());
    assert_eq!(server.name, "scholar");
    assert_eq!(server.command, command);
    assert_eq!(server.env_vars, ["SCHOLAR_URL", "SCHOLAR_AGENT_TOKEN"]);
    assert!(server.args.is_empty());
    assert!(!server.auto_approve);

    let mut options = Options {
        allow_suggestions: true,
        semantic: false,
    };
    let proposals = scholar(command, &policy, options);
    assert_eq!(proposals.env_vars, server.env_vars);
    assert_eq!(proposals.args, ["--allow-suggestions"]);

    options.semantic = true;
    for mode in ["write", "full", "read-only", "unknown"] {
        policy.mode = mode.into();
        let server = scholar(command, &policy, options);
        assert!(!server.auto_approve);
        assert_eq!(
            server.env_vars,
            [
                "SCHOLAR_URL",
                "SCHOLAR_AGENT_TOKEN",
                "SCHOLAR_CONTENT_TOKEN"
            ]
        );
        if matches!(mode, "write" | "full") {
            assert_eq!(server.args, ["--allow-suggestions", "--semantic"]);
        } else {
            assert_eq!(server.args, ["--semantic"]);
        }
    }
}

#[cfg(feature = "scholar")]
#[test]
fn scholar_semantic_search_does_not_enable_proposals_on_writable_workers() {
    use fridica_agent::scholar::{scholar, Options};

    let mut s = spec(Backend::Codex);
    let options = Options {
        semantic: true,
        ..Options::default()
    };
    s.mcp_servers
        .push(scholar("fridica-scholar-mcp", &s.policy, options));

    let words = codex::command(&s, &[]);
    let server = words
        .iter()
        .find(|w| w.starts_with("mcp_servers.scholar={"))
        .unwrap();
    assert!(server.contains(r#"args=["--semantic"]"#));
    assert!(server
        .contains(r#"env_vars=["SCHOLAR_URL","SCHOLAR_AGENT_TOKEN","SCHOLAR_CONTENT_TOKEN"]"#));
    assert!(!server.contains("default_tools_approval_mode"));

    for words in [
        claude::command(&s, "", "session", ""),
        qoder::worker_args(&s, "", ""),
    ] {
        let index = words.iter().position(|w| w == "--mcp-config").unwrap();
        let config: Value = serde_json::from_str(&words[index + 1]).unwrap();
        let server = &config["mcpServers"]["scholar"];
        assert_eq!(server["command"], "fridica-scholar-mcp");
        assert_eq!(server["args"], json!(["--semantic"]));
        assert!(!words.iter().any(|w| w.contains("mcp__scholar__*")));
    }
}

#[test]
fn explicit_mcp_definitions_replace_ambient_entries_without_reading_secrets() {
    let mut s = spec(Backend::Codex);
    s.mcp_servers.push(McpServer {
        name: "github".into(),
        command: "/opt/server".into(),
        args: vec!["stdio".into(), "a\"b".into()],
        env_vars: vec!["WORKER_TOKEN".into()],
        auto_approve: false,
    });
    let words = codex::command(&s, &["github".into(), "ambient".into()]);
    let disabled = words
        .iter()
        .position(|w| w == "mcp_servers.github.enabled=false")
        .unwrap();
    let explicit = words
        .iter()
        .position(|w| w.starts_with("mcp_servers.github={"))
        .unwrap();
    assert!(disabled < explicit);
    assert!(words[explicit].contains("env_vars=[\"WORKER_TOKEN\"]"));
    assert!(!words[explicit].contains("url="));
    let words = claude::command(&s, "", "session", "");
    let index = words.iter().position(|w| w == "--mcp-config").unwrap();
    let config: Value = serde_json::from_str(&words[index + 1]).unwrap();
    assert_eq!(
        config["mcpServers"]["github"]["env"]["WORKER_TOKEN"],
        "${WORKER_TOKEN:-}"
    );
    assert_eq!(config["mcpServers"].as_object().unwrap().len(), 1);
    assert!(!words.iter().any(|w| w.contains("mcp__github__*")));
    let words = qoder::worker_args(&s, "", "");
    let index = words.iter().position(|w| w == "--mcp-config").unwrap();
    let config: Value = serde_json::from_str(&words[index + 1]).unwrap();
    assert_eq!(config["mcpServers"]["github"]["command"], "/opt/server");
    assert!(config["mcpServers"]["github"].get("env").is_none());
    assert!(!words.iter().any(|w| w.contains("mcp__github__*")));
    assert!(!codex::command(&s, &[])
        .iter()
        .any(|w| w.contains("default_tools_approval_mode")));
    s.mcp_servers[0].auto_approve = true;
    assert!(codex::command(&s, &[])
        .iter()
        .any(|w| w.contains("default_tools_approval_mode=\"approve\"")));
    let words = claude::command(&s, "", "session", "");
    let index = words.iter().position(|w| w == "--allowedTools").unwrap();
    assert_eq!(words[index + 1], "Read,Glob,Grep,mcp__github__*");
    assert!(qoder::worker_args(&s, "", "")
        .windows(2)
        .any(|w| w == ["--allowed-tools", "mcp__github__*"]));
    let original = s.clone();
    s.mcp_servers[0].args.push("--read-only".into());
    assert_ne!(s, original);
}

#[tokio::test]
async fn explicit_mcp_is_rejected_when_forbidden_duplicated_or_invalid() {
    let server = McpServer {
        name: "github".into(),
        command: "server".into(),
        args: vec![],
        env_vars: vec![],
        auto_approve: false,
    };
    for kind in 0..5 {
        let mut s = spec(Backend::Codex);
        s.mcp_servers = vec![server.clone()];
        let mut options = Options::default();
        match kind {
            0 => s.forbid_mcp = true,
            1 => s.mcp_servers.push(server.clone()),
            2 => s.mcp_servers[0].name = "invalid.alias".into(),
            3 => s.mcp_servers[0].env_vars.push("NOT-AN-ENV".into()),
            _ => options.disabled_mcp_servers.push("invalid.alias".into()),
        }
        let launch = Arc::new(Launch {
            script: codex("ok"),
            commands: Mutex::new(vec![]),
        });
        let result = Agent::new(
            s,
            options,
            launch.clone(),
            Arc::new(Ids),
            Arc::new(Log::default()),
        );
        assert!(result.is_err());
        assert!(launch.commands.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn codex_mcp_tool_elicitations_reach_the_approver_without_persistent_grants() {
    use ApprovalDecision::{Deny, Once, Session};
    let accept = json!({"action":"accept","content":{},"_meta":null});
    let decline = json!({"action":"decline","content":null,"_meta":null});
    let params = json!({
        "threadId":"thread-1","turnId":"turn-1","serverName":"overleaf",
        "mode":"form","message":"Allow overleaf to run native_suggest_edit?",
        "requestedSchema":{"type":"object","properties":{}},
        "_meta":{
            "codex_approval_kind":"mcp_tool_call","persist":["session","always"],
            "tool_title":"Suggest an edit","tool_description":"Create a pending revision",
            "tool_params":{"project_id":"project-1","path":"main.tex","old_string":"old",
                "new_string":"new","expected_version":95,"strict_version":true,
                "track":"on","operation_id":"00000000-0000-4000-8000-000000000002"},
            "tool_params_display":[]
        }
    });
    let mut form = params.clone();
    form["requestedSchema"]["properties"] = json!({"password":{"type":"string"}});
    let mut no_args = params.clone();
    no_args["_meta"]
        .as_object_mut()
        .unwrap()
        .remove("tool_params");
    let mut invalid_args = params.clone();
    invalid_args["_meta"]["tool_params"] = json!(["invalid"]);
    let mut unrelated = params.clone();
    unrelated["_meta"]["codex_approval_kind"] = json!("other");
    for (decision, policy, p, expected, approval_count) in [
        (Once, "on-request", params.clone(), accept.clone(), 2),
        (Session, "on-request", params.clone(), accept.clone(), 2),
        (Deny, "on-request", params.clone(), decline.clone(), 2),
        (Once, "never", params.clone(), decline.clone(), 0),
        (Once, "on-request", no_args, accept.clone(), 2),
        (Once, "on-request", invalid_args, Value::Null, 0),
        (Once, "on-request", form, Value::Null, 0),
        (Once, "on-request", unrelated, Value::Null, 0),
    ] {
        let p_for_wire = p.clone();
        let script: Script = Arc::new(move |m| {
            let request =
                |id| json!({"id":id,"method":"mcpServer/elicitation/request","params":p_for_wire});
            match m["method"].as_str() {
                Some("initialize") => vec![json!({"id":m["id"],"result":{}})],
                Some("thread/start") => {
                    vec![json!({"id":m["id"],"result":{"thread":{"id":"thread-1"}}})]
                }
                Some("turn/start") => vec![
                    json!({"id":m["id"],"result":{"turn":{"id":"turn-1"}}}),
                    request(701),
                ],
                _ if m["id"] == 701 => vec![request(702)],
                _ if m["id"] == 702 => vec![
                    json!({"method":"item/completed","params":{"threadId":"thread-1","turnId":"turn-1","item":{"type":"agentMessage","text":"done"}}}),
                    json!({"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}),
                ],
                _ => vec![],
            }
        });
        let mut s = spec(Backend::Codex);
        s.policy.approvals = policy.into();
        let log = Arc::new(Log::default());
        let approver = Arc::new(Decide(decision, Mutex::new(vec![])));
        let agent = Agent::new(
            s,
            Options::default(),
            Arc::new(Launch {
                script,
                commands: Mutex::new(vec![]),
            }),
            Arc::new(Ids),
            log.clone(),
        )
        .unwrap();
        assert_eq!(
            agent
                .run(turn("Review.", approver.clone(), None))
                .await
                .unwrap()
                .text,
            "done"
        );
        let requests = approver.1.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            approval_count,
            "{decision:?}, {policy}, {p}"
        );
        for request in requests {
            assert_eq!(request.kind, "tool");
            assert_eq!(request.detail, p);
            assert_eq!(
                request.summary,
                "Allow overleaf to run native_suggest_edit?"
            );
            assert!(request.cache_key.is_empty());
            assert!(["701", "702"].contains(&request.backend_request_id.as_str()));
        }
        let log = log.0.lock().unwrap().clone();
        for id in [701, 702] {
            let response = log
                .iter()
                .filter(|e| e["direction"] == "send_intent")
                .map(|e| &e["message"])
                .find(|m| m["id"] == id)
                .unwrap();
            if expected.is_null() {
                assert_eq!(response["error"]["code"], -32601);
            } else {
                assert_eq!(response["result"], expected);
                assert!(response.get("error").is_none());
            }
        }
        agent.close().await.unwrap();
    }
}
