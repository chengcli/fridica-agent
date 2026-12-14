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
