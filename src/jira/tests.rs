use super::*;
use rmcp::{model::ClientConfig, ServiceExt};
use serde_json::{json, Value};
use wiremock::{
    matchers::{header, method, path, query_param},
    Mock, MockServer, Request, ResponseTemplate,
};

fn catalog(request: &Request) -> ResponseTemplate {
    let message: Value = request.body_json().unwrap();
    let result = match message["method"].as_str().unwrap() {
        "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},
            "serverInfo":{"name":"mock-atlassian","version":"1"}}),
        "notifications/initialized" => return ResponseTemplate::new(202),
        "tools/list" if message["params"]["cursor"] == "next" => json!({"tools":[
            {"name":"editJiraIssue","inputSchema":{"type":"object","required":["cloudId"]}}],
        }),
        "tools/list" => json!({"nextCursor":"next","tools":[
            {"name":"listJiraProjects","inputSchema":{"type":"object"}},
            {"name":"executeWrite","inputSchema":{"type":"object"}},
            {"name":"deleteJiraIssue","inputSchema":{"type":"object"}}]}),
        "tools/call" => {
            let args = &message["params"]["arguments"];
            match message["params"]["name"].as_str().unwrap() {
                "listJiraProjects" if args["cloudId"] == "inaccessible" => {
                    json!({"isError":true,"content":[{"type":"text","text":"private upstream detail"}]})
                }
                "listJiraProjects" => {
                    assert_eq!(args["cloudId"], "site");
                    json!({"content":[{"type":"text","text":"{\"values\":[]}" }]})
                }
                "editJiraIssue" => {
                    assert_eq!(
                        args,
                        &json!({"cloudId":"site","issueIdOrKey":"PM-12","fields":{"summary":"Updated"}})
                    );
                    json!({"content":[{"type":"text","text":"Updated PM-12"}]})
                }
                "searchJiraIssuesUsingJql" if args["jql"] == "refused" => {
                    json!({"isError":true,"content":[{"type":"text","text":"private upstream detail"}]})
                }
                "searchJiraIssuesUsingJql" => {
                    assert_eq!(args["cloudId"], "site");
                    assert_eq!(args["fields"], json!(["status", "updated"]));
                    let issue = |n: u32| json!({"key":format!("PM-{n}"),"fields":{"updated":"2026-12-13T16:14-0500"}});
                    let data = match (
                        args["nextPageToken"].as_str(),
                        args["jql"].as_str().unwrap(),
                    ) {
                        (_, "loop") => {
                            json!({"issues":[issue(1)],"nextPageToken":"same","isLast":false})
                        }
                        (None, "empty") => json!({"issues":[],"isLast":true}),
                        (None, "unknown") => json!({"issues":[]}),
                        (None, "no cursor") => json!({"issues":[issue(1)],"isLast":false}),
                        (None, "empty prefix") => {
                            json!({"issues":[],"isLast":false,"nextPageToken":"page"})
                        }
                        (None, "conflict") => {
                            json!({"issues":[issue(1)],"isLast":true,"nextPageToken":"page"})
                        }
                        (None, "wrong total") => {
                            json!({"issues":[issue(1)],"isLast":true,"total":2})
                        }
                        (None, "bounded" | "complete" | "duplicate" | "short") => {
                            json!({"issues":[issue(1)],"nextPageToken":"page","isLast":false})
                        }
                        (Some("page"), "complete") => json!({"issues":[issue(2)],"isLast":true}),
                        (Some("page"), "duplicate") => json!({"issues":[issue(1)],"isLast":true}),
                        (Some("page"), "short") => {
                            json!({"issues":[issue(2)],"nextPageToken":"more","isLast":false})
                        }
                        (None, _) => {
                            assert_eq!(args["maxResults"], 3);
                            assert_eq!(args["view"], "evidence");
                            json!({"issues":[issue(1), issue(2)],"nextPageToken":"p2","isLast":false})
                        }
                        (Some("p2"), _) => {
                            assert_eq!(args["maxResults"], 1);
                            json!({"issues":[issue(3), issue(4)],"isLast":true})
                        }
                        other => panic!("unexpected page {other:?}"),
                    };
                    json!({"content":[{"type":"text","text":json!({"data":data}).to_string()}]})
                }
                other => panic!("unexpected tool {other}"),
            }
        }
        other => panic!("unexpected method {other}"),
    };
    ResponseTemplate::new(200)
        .set_body_json(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
}

async fn server(auth: &str) -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v2/mcp"))
        .and(query_param("tools", "all"))
        .and(header("Authorization", auth))
        .respond_with(catalog)
        .mount(&server)
        .await;
    let endpoint = format!("{}/v2/mcp?tools=all", server.uri());
    (server, endpoint)
}

#[tokio::test]
async fn stdio_protocol_exposes_and_forwards_only_discovered_jira_tools() {
    let (http, endpoint) = server("Basic YUBiOnRlc3Q=").await;
    let (bridge, upstream) =
        remote_mcp::connect(&endpoint, authorization("test", "a@b").unwrap(), CATALOG)
            .await
            .unwrap();
    let (a, b) = tokio::io::duplex(16384);
    let task = tokio::spawn(async move { bridge.serve(a).await.unwrap().waiting().await.unwrap() });
    let local = ClientConfig::default().serve(b).await.unwrap();
    let tools = local.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[1].name, "editJiraIssue");
    assert_eq!(tools[1].input_schema["required"], json!(["cloudId"]));
    for name in ["deleteJiraIssue", "executeWrite", "createJiraIssue"] {
        assert!(local
            .call_tool_once(CallToolRequestParams::new(name))
            .await
            .is_err());
    }
    assert!(http
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| request.body_json::<Value>().unwrap()["method"] != "tools/call"));
    let args = json!({"cloudId":"site","issueIdOrKey":"PM-12","fields":{"summary":"Updated"}});
    let request = CallToolRequestParams::new("editJiraIssue")
        .with_arguments(args.as_object().unwrap().clone());
    let CallToolResponse::Complete(response) = local.call_tool_once(request).await.unwrap() else {
        panic!("expected completed edit");
    };
    assert!(serde_json::to_string(&response)
        .unwrap()
        .contains("Updated PM-12"));
    local.cancel().await.unwrap();
    task.await.unwrap();
    upstream.cancel().await.unwrap();
}

#[tokio::test]
async fn doctor_checks_the_requested_site_and_reports_remote_errors_privately() {
    let (http, endpoint) = server("Bearer test").await;
    let auth = authorization("test", "").unwrap();
    assert_eq!(
        probe_at(&endpoint, auth.clone(), Some("site".into()), CATALOG)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        probe_at(&endpoint, auth.clone(), Some("site".into()), READ_CATALOG)
            .await
            .unwrap(),
        1
    );
    let error = probe_at(&endpoint, auth, Some("inaccessible".into()), CATALOG)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("project listing failed"));
    assert!(!error.to_string().contains("private upstream detail"));
    let calls: Vec<Value> = http
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json::<Value>().unwrap())
        .filter(|message| message["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 3);
    assert!(calls
        .iter()
        .all(|message| message["params"]["name"] == "listJiraProjects"));
}

#[tokio::test]
async fn cross_product_search_alone_does_not_enable_jira() {
    let http = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &Request| {
            let message: Value = request.body_json().unwrap();
            if message["method"] != "tools/list" {
                return catalog(request);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": message["id"],
                "result": {"tools": [{"name":"search", "inputSchema":{"type":"object"}}]}
            }))
        })
        .mount(&http)
        .await;
    let error = probe_at(&http.uri(), "Bearer test".into(), None, CATALOG)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), CATALOG.unavailable);
}

#[test]
fn attachment_and_credentials() {
    let spec = jira("fridica-agent-jira");
    assert!(spec.valid() && !spec.auto_approve && spec.args.is_empty());
    assert_eq!(spec.env_vars, ["JIRA_API_TOKEN", "JIRA_EMAIL"]);
    assert_eq!(READ_TOKEN_ENV, TOKEN_ENV);
    for (token, email) in [("", ""), ("x\ny", ""), ("test", "a:b")] {
        assert!(authorization(token, email).is_err());
    }
}

#[tokio::test]
async fn reader_rejects_a_direct_write_call_before_forwarding() {
    let (http, endpoint) = server("Bearer reader").await;
    let (bridge, upstream) = remote_mcp::connect(&endpoint, "Bearer reader".into(), READ_CATALOG)
        .await
        .unwrap();
    let (a, b) = tokio::io::duplex(16384);
    let task = tokio::spawn(async move { bridge.serve(a).await.unwrap().waiting().await.unwrap() });
    let client = ClientConfig::default().serve(b).await.unwrap();
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "listJiraProjects");
    assert!(client
        .call_tool_once(CallToolRequestParams::new("editJiraIssue"))
        .await
        .is_err());
    assert!(http
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.body_json::<Value>().unwrap()["method"] != "tools/call"));
    client.cancel().await.unwrap();
    task.await.unwrap();
    upstream.cancel().await.unwrap();
}

#[tokio::test]
async fn board_search_pages_up_to_the_limit_and_hides_upstream_errors() {
    let http = board_server(&[
        "listJiraProjects",
        "searchJiraIssuesUsingJql",
        "editJiraIssue",
    ])
    .await;
    let board = Board::connect_at(&http.uri(), "Bearer reader".into())
        .await
        .unwrap();
    // The read-only catalog keeps the write tool out.
    assert_eq!(board.bridge.tools.len(), 2);
    let issues = board
        .search(
            "site",
            "sprint = 7",
            &["status", "updated"],
            Some("evidence"),
            3,
        )
        .await
        .unwrap();
    let keys: Vec<_> = issues.iter().map(|i| i["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["PM-1", "PM-2", "PM-3"]);
    let clipped = board
        .search_with_coverage(
            "site",
            "sprint = 7",
            &["status", "updated"],
            Some("evidence"),
            3,
        )
        .await
        .unwrap();
    assert_eq!(clipped.issues, issues);
    assert_eq!(clipped.coverage, Coverage::Truncated);
    let refused = board
        .search("site", "refused", &["status", "updated"], None, 3)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refused, "Jira search was refused");
    let looped = board
        .search("site", "loop", &["status", "updated"], None, 300)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(looped, "Jira search repeated a page");
    board.close().await;
}

#[tokio::test]
async fn board_needs_an_unambiguous_last_page_to_claim_coverage() {
    use Coverage::*;
    let http = board_server(&[SEARCH]).await;
    let board = Board::connect_at(&http.uri(), "Bearer reader".into())
        .await
        .unwrap();
    for (query, limit, count, coverage) in [
        ("empty", 100, 0, Complete),
        ("complete", 2, 2, Complete),
        ("bounded", 0, 0, Truncated),
        ("bounded", 1, 1, Truncated),
        ("short", 100, 2, Truncated), // exhausted the two-page budget
        ("unknown", 100, 0, Uncertain),
        ("empty prefix", 100, 0, Uncertain),
        ("no cursor", 100, 1, Uncertain),
        ("conflict", 100, 1, Uncertain),
        ("wrong total", 100, 1, Uncertain),
        ("duplicate", 100, 2, Uncertain),
    ] {
        let result = board
            .search_with_coverage("site", query, &["status", "updated"], None, limit)
            .await
            .unwrap();
        assert_eq!(result.issues.len(), count, "{query}");
        assert_eq!(result.coverage, coverage, "{query}");
    }
    board.close().await;
}

/// A site offering exactly `tools`; calls go to the shared catalog.
async fn board_server(tools: &'static [&'static str]) -> MockServer {
    let http = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("Authorization", "Bearer reader"))
        .respond_with(move |request: &Request| {
            let message: Value = request.body_json().unwrap();
            if message["method"] != "tools/list" {
                return catalog(request);
            }
            let tools: Vec<_> = tools
                .iter()
                .map(|name| json!({"name":name,"inputSchema":{"type":"object"}}))
                .collect();
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":message["id"],"result":{"tools":tools}}))
        })
        .mount(&http)
        .await;
    http
}

#[tokio::test]
async fn board_needs_the_search_tool() {
    let http = board_server(&["listJiraProjects"]).await;
    let error = Board::connect_at(&http.uri(), "Bearer reader".into())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("search:jira:agent-interface"), "{error}");
}

const TARGET: Transition<'static> = Transition {
    cloud_id: "https://demo-1.atlassian.net",
    issue_id: "10001",
    transition_id: "31",
};

#[tokio::test]
async fn transition_rejects_unscoped_targets_before_connecting() {
    let http = MockServer::start().await;
    for target in [
        Transition {
            cloud_id: "https://demo.atlassian.net/other",
            ..TARGET
        },
        Transition {
            cloud_id: "https://untrusted.org@demo.atlassian.net",
            ..TARGET
        },
        Transition {
            cloud_id: "https://a.b.atlassian.net",
            ..TARGET
        },
        Transition {
            cloud_id: "http://demo.atlassian.net",
            ..TARGET
        },
        Transition {
            cloud_id: "https://demo.atlassian.net.example.org",
            ..TARGET
        },
        Transition {
            issue_id: "PM-1",
            ..TARGET
        },
        Transition {
            issue_id: "0",
            ..TARGET
        },
        Transition {
            transition_id: "31,21",
            ..TARGET
        },
    ] {
        let result = transition::transition_at(
            &http.uri(),
            "Bearer writer".into(),
            target,
            std::time::Duration::from_secs(3),
        )
        .await;
        assert_eq!(result, TransitionOutcome::NotSent);
    }
    assert!(http.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn transition_is_one_scoped_attempt_and_never_confirms_its_own_result() {
    use std::time::Duration;
    use TransitionOutcome::*;
    for (mode, expected) in [
        ("missing", NotSent),
        ("unsupported", NotSent),
        ("extra required", NotSent),
        ("success", NeedsReadback),
        ("other issue", Unknown),
        ("refused", Unknown),
        ("unreadable", Unknown),
        ("timeout", Unknown),
        ("unavailable", Unknown),
    ] {
        let http = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("Authorization", "Bearer writer"))
            .respond_with(move |request: &Request| {
                let message: Value = request.body_json().unwrap();
                let rpc = |result: Value| ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":message["id"],"result":result}));
                match message["method"].as_str().unwrap() {
                    "tools/list" => {
                        let mut schema = json!({
                            "type":"object", "required":["transition","cloudId","issueIdOrKey"],
                            "properties":{
                                "cloudId":{"type":"string"}, "issueIdOrKey":{"type":"string"},
                                "transition":{"type":"object","required":["id"],"properties":{"id":{"type":"string"}}}
                            }
                        });
                        if mode == "unsupported" {
                            schema["properties"]["transition"]["type"] = json!("string");
                        }
                        if mode == "extra required" {
                            schema["required"].as_array_mut().unwrap().push(json!("fields"));
                        }
                        let mut tools = vec![json!({"name":"editJiraIssue","inputSchema":{"type":"object"}})];
                        if mode != "missing" {
                            tools.push(json!({"name":"transitionJiraIssue","inputSchema":schema}));
                        }
                        rpc(json!({"tools":tools}))
                    }
                    "tools/call" => {
                        if mode == "unavailable" {
                            return ResponseTemplate::new(503);
                        }
                        let id = if mode == "other issue" { "10002" } else { "10001" };
                        let mut text = json!({"data":{"id":id,"fields":{"status":{"id":"7"}}}}).to_string();
                        if mode == "unreadable" {
                            text = "private upstream detail".into();
                        }
                        let response = rpc(json!({"isError":mode == "refused","content":[{"type":"text","text":text}]}));
                        if mode == "timeout" {
                            response.set_delay(Duration::from_secs(2))
                        } else {
                            response
                        }
                    }
                    "notifications/cancelled" => ResponseTemplate::new(202),
                    _ => catalog(request),
                }
            })
            .mount(&http).await;
        let wait = if mode == "timeout" {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(5)
        };
        let result =
            transition::transition_at(&http.uri(), "Bearer writer".into(), TARGET, wait).await;
        assert_eq!(result, expected, "{mode}");
        let calls: Vec<Value> = http
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.body_json::<Value>().unwrap())
            .filter(|msg| msg["method"] == "tools/call")
            .collect();
        assert_eq!(calls.len(), usize::from(expected != NotSent), "{mode}");
        if let Some(call) = calls.first() {
            assert_eq!(call["params"]["name"], "transitionJiraIssue");
            assert_eq!(
                call["params"]["arguments"],
                json!({
                    "cloudId":"https://demo-1.atlassian.net",
                    "issueIdOrKey":"10001",
                    "transition":{"id":"31"}
                })
            );
        }
    }
}
