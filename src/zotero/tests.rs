use super::*;
use std::sync::{Arc, Mutex};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

#[derive(Default, Clone)]
struct Fake {
    offline: bool,
    writable: bool,
    writes: Arc<Mutex<Vec<Value>>>,
}

impl ServerHandler for Fake {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = [
            "zotero_get_collections",
            "zotero_search_items",
            "zotero_write_capabilities",
            "zotero_add_item",
            "zotero_delete_item",
        ]
        .iter()
        .map(|name| {
            serde_json::from_value(json!({"name":name,"inputSchema":{"type":"object"}})).unwrap()
        })
        .collect();
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let text = match request.name.as_ref() {
            "zotero_get_collections" if self.offline => {
                "# Zotero Collections\n\nError fetching collections: offline"
            }
            "zotero_get_collections" => {
                "# Zotero Collections\n\nNo collections found in your Zotero library."
            }
            "zotero_write_capabilities" if self.writable => "**Mode:** local — available",
            "zotero_write_capabilities" => "**Mode:** none — unavailable",
            "zotero_search_items" => {
                assert_eq!(request.arguments.unwrap()["query"], "planet");
                "Local planet paper"
            }
            "zotero_add_item" => {
                self.writes
                    .lock()
                    .unwrap()
                    .push(Value::Object(request.arguments.unwrap()));
                "Created item"
            }
            _ => panic!("unexpected upstream tool"),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

async fn serve(server: impl ServerHandler) -> Client {
    let (a, b) = tokio::io::duplex(65536);
    tokio::spawn(async move { server.serve(a).await.unwrap().waiting().await.unwrap() });
    ClientConfig::default().serve(b).await.unwrap()
}

#[tokio::test]
async fn disconnected_or_read_only_libraries_never_offer_import() {
    let offline = Fake {
        offline: true,
        writable: true,
        ..Default::default()
    };
    let library = Library::connect(serve(offline).await, CROSSREF.into(), false)
        .await
        .ok();
    let client = serve(Bridge(library)).await;
    assert!(client.list_all_tools().await.unwrap().is_empty());

    for (writable, read_only) in [(false, false), (true, true)] {
        let fake = Fake {
            writable,
            ..Default::default()
        };
        let library = Library::connect(serve(fake).await, CROSSREF.into(), read_only)
            .await
            .unwrap();
        let client = serve(Bridge(Some(library))).await;
        let tools = client.list_all_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "zotero_search_items");
        assert!(invoke(&client, ADD, json!({})).await.is_err());
        let result = invoke(&client, "zotero_search_items", json!({"query":"planet"}))
            .await
            .unwrap();
        assert_eq!(message(&result), "Local planet paper");
    }
}

#[tokio::test]
async fn only_verified_publications_reach_duplicate_safe_import() {
    let http = MockServer::start().await;
    for (id, kind) in [("paper", "journal-article"), ("preprint", "posted-content")] {
        Mock::given(method("GET")).and(path(format!("/works/10.1234%2F{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"message":{
                "DOI":format!("10.1234/{id}"),"type":kind,"published-online":{"date-parts":[[2020,2,1]]}
            }}))).expect(1).mount(&http).await;
    }
    let fake = Fake {
        writable: true,
        ..Default::default()
    };
    let library = Library::connect(
        serve(fake.clone()).await,
        format!("{}/works/", http.uri()),
        false,
    )
    .await
    .unwrap();
    let client = serve(Bridge(Some(library))).await;
    assert!(invoke(&client, "zotero_add_item", json!({})).await.is_err());
    for doi in [
        "arXiv:2401.00001",
        "https://doi.org/10.48550/arXiv.2401.00001",
        "10.1234/foo,10.1234/bar",
        "10.1234/preprint",
    ] {
        let result = invoke(&client, ADD, json!({"doi":doi})).await.unwrap();
        assert_eq!(result.is_error, Some(true));
    }
    let result = invoke(
        &client,
        ADD,
        json!({"doi":"https://doi.org/10.1234/Paper","if_exists":"duplicate"}),
    )
    .await
    .unwrap();
    assert_eq!(message(&result), "Created item");
    assert_eq!(
        *fake.writes.lock().unwrap(),
        vec![json!({
            "source_type":"doi","source":"10.1234/paper","attach_mode":"none","if_exists":"skip"
        })]
    );
    assert_eq!(http.received_requests().await.unwrap().len(), 2);
}

#[test]
fn publication_requires_matching_doi_and_past_or_present_date() {
    let today = NaiveDate::from_ymd_opt(2025, 5, 1).unwrap();
    let doi = "10.1234/sample";
    let mut record = json!({"DOI":doi,"type":"proceedings-article"});
    for date in [json!([]), json!([2025, 5, 2]), json!([2025, 2, 31])] {
        record["published"] = json!({"date-parts":[date]});
        assert!(!published(&record, doi, today));
    }
    record["published"] = json!({"date-parts":[[2025]]});
    record["published-print"] = json!({"date-parts":[[2025,6]]});
    assert!(!published(&record, doi, today));
    record["published-online"] = json!({"date-parts":[[2025,5,1]]});
    assert!(published(&record, doi, today));
    assert!(!published(&record, "10.1234/other", today));
    record["relation"] = json!({"is-preprint-of":[{}]});
    assert!(!published(&record, doi, today));
}
