//! Optional local literature tools backed by the worker's zotero-mcp.
use anyhow::{anyhow, bail, ensure, Result};
use chrono::{NaiveDate, Utc};
use rmcp::{
    model::*,
    service::{RequestContext, RunningService},
    ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceExt,
};
use serde_json::{json, Value};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub const INSTRUCTIONS: &str = include_str!("../literature.txt");
const CROSSREF: &str = "https://api.crossref.org/works/";
const ADD: &str = "zotero_add_publication";
const READ: &[&str] = &[
    "zotero_search_items",
    "zotero_get_item_metadata",
    "zotero_get_item_fulltext",
];
type Client = RunningService<RoleClient, ClientConfig>;

/// Attach the Fridica bridge on the execution target. Never preapprove writes.
pub fn zotero(command: impl Into<String>) -> crate::McpServer {
    crate::McpServer {
        name: "zotero".into(),
        command: command.into(),
        args: vec![],
        env_vars: vec![],
        auto_approve: false,
    }
}

struct Library {
    client: Client,
    tools: Vec<Tool>,
    crossref: String,
}

async fn invoke(client: &Client, name: &str, args: Value) -> Result<CallToolResult> {
    let mut call = CallToolRequestParams::new(name.to_owned());
    call.arguments = args.as_object().cloned();
    let Ok(CallToolResponse::Complete(mut result)) = client.call_tool_once(call).await else {
        bail!("Zotero call failed. Check the library before retrying a write.")
    };
    // zotero-mcp can report application errors as successful text responses.
    if message(&result).starts_with("Error") {
        result.is_error = Some(true);
    }
    Ok(result)
}

fn message(result: &CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map_or("", |c| &c.text)
}

async fn can_write(client: &Client) -> bool {
    let request = invoke(client, "zotero_write_capabilities", json!({}));
    let Ok(Ok(caps)) = timeout(Duration::from_secs(3), request).await else {
        return false;
    };
    caps.is_error != Some(true)
        && message(&caps).lines().any(|line| {
            line.starts_with("**Mode:** local ") || line.starts_with("**Mode:** hybrid ")
        })
}

impl Library {
    async fn connect(client: Client, crossref: String, read_only: bool) -> Result<Self> {
        let mut tools = client.list_all_tools().await?;
        let has = |name: &str| tools.iter().any(|t| t.name == name);
        ensure!(
            has("zotero_search_items") && has("zotero_get_collections"),
            "missing library tools"
        );
        // A running server may have no usable library. Some versions report
        // read failures in Markdown with isError=false, even under a valid heading.
        let probe = invoke(&client, "zotero_get_collections", json!({"limit":1})).await?;
        ensure!(
            probe.is_error != Some(true)
                && message(&probe).starts_with("# Zotero Collections")
                && !message(&probe).contains("Error fetching collections"),
            "no connected library"
        );
        let writable = !read_only
            && has("zotero_add_item")
            && has("zotero_write_capabilities")
            && can_write(&client).await;
        tools.retain(|t| READ.contains(&t.name.as_ref()));
        if writable {
            tools.push(serde_json::from_value(json!({
                "name": ADD,
                "description":"Add one missing published work by publisher DOI after checking the library. Skips duplicate DOIs. Never use for preprints.",
                "inputSchema":{"type":"object","properties":{"doi":{"type":"string"}},"required":["doi"],"additionalProperties":false},
                "annotations":{"readOnlyHint":false,"destructiveHint":false,"openWorldHint":true}
            }))?);
        }
        Ok(Self {
            client,
            tools,
            crossref,
        })
    }

    async fn call(&self, name: &str, args: Value) -> Result<CallToolResult> {
        if name != ADD {
            return invoke(&self.client, name, args).await;
        }
        let doi = publication_doi(args["doi"].as_str().unwrap_or_default())?;
        let mut url = reqwest::Url::parse(&self.crossref)?;
        url.path_segments_mut()
            .expect("Crossref base URL")
            .pop_if_empty()
            .push(&doi);
        let record: Value = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            published(&record["message"], &doi, Utc::now().date_naive()),
            "Crossref could not confirm a published version. Skipping import."
        );
        // Construct the request here so callers cannot select file/URL imports,
        // supply multiple works, change existing items, or request attachments.
        invoke(
            &self.client,
            "zotero_add_item",
            json!({
                "source":doi, "source_type":"doi", "if_exists":"skip", "attach_mode":"none"
            }),
        )
        .await
    }
}

fn publication_doi(input: &str) -> Result<String> {
    let raw = input.trim().to_ascii_lowercase();
    let doi = raw
        .strip_prefix("https://doi.org/")
        .or_else(|| raw.strip_prefix("doi:"))
        .unwrap_or(&raw)
        .trim();
    let (prefix, suffix) = doi
        .strip_prefix("10.")
        .and_then(|s| s.split_once('/'))
        .ok_or_else(|| anyhow!("Expected a publisher DOI"))?;
    ensure!(
        (4..=9).contains(&prefix.len())
            && prefix.bytes().all(|b| b.is_ascii_digit())
            && !suffix.is_empty()
            && !suffix.contains("arxiv")
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._;()/:".contains(&b)),
        "Expected one non-arXiv publisher DOI"
    );
    Ok(doi.to_owned())
}

fn published(work: &Value, doi: &str, today: NaiveDate) -> bool {
    if !work["DOI"]
        .as_str()
        .is_some_and(|d| d.eq_ignore_ascii_case(doi))
        || !matches!(
            work["type"].as_str(),
            Some("journal-article" | "proceedings-article" | "book-chapter" | "book" | "monograph")
        )
        || !work["relation"]["is-preprint-of"].is_null()
    {
        return false;
    }
    let dated =
        |field: &str| publication_date(&work[field]["date-parts"][0]).is_some_and(|d| d <= today);
    if work["published-online"].is_null() && work["published-print"].is_null() {
        dated("published")
    } else {
        dated("published-online") || dated("published-print")
    }
}

// Crossref dates may have just a year or a year and month.
fn publication_date(parts: &Value) -> Option<NaiveDate> {
    let parts: Vec<u32> = serde_json::from_value(parts.clone()).ok()?;
    let (year, month, day) = match parts.as_slice() {
        [y] => (*y, 1, 1),
        [y, m] => (*y, *m, 1),
        [y, m, d] => (*y, *m, *d),
        _ => return None,
    };
    NaiveDate::from_ymd_opt(i32::try_from(year).ok().filter(|y| *y > 0)?, month, day)
}

struct Bridge(Option<Library>);

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "fridica-agent-zotero",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(if self.0.is_some() {
                INSTRUCTIONS
            } else {
                "Zotero unavailable. Continue with external literature search."
            })
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: self.0.as_ref().map(|l| l.tools.clone()).unwrap_or_default(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let library = self
            .0
            .as_ref()
            .filter(|l| l.tools.iter().any(|t| t.name == request.name))
            .ok_or_else(|| McpError::invalid_params("Unknown or unavailable Zotero tool", None))?;
        let call = library.call(
            &request.name,
            Value::Object(request.arguments.unwrap_or_default()),
        );
        let result = tokio::select! {
            _ = context.ct.cancelled() => return Err(McpError::internal_error("Zotero request cancelled", None)),
            result = timeout(Duration::from_secs(90), call) => result.unwrap_or_else(|_| Err(anyhow!("Zotero timeout. Check library before retrying."))),
        };
        Ok(result
            .unwrap_or_else(|e| CallToolResult::error(vec![ContentBlock::text(e.to_string())]))
            .into())
    }
}

async fn start(read_only: bool) -> Result<(tokio::process::Child, Library)> {
    let mut child = Command::new("zotero-mcp")
        .arg("serve")
        .env("ZOTERO_LOCAL", "true")
        .env("ZOTERO_NO_CLAUDE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let client = ClientConfig::default()
        .serve((child.stdout.take().unwrap(), child.stdin.take().unwrap()))
        .await?;
    Ok((
        child,
        Library::connect(client, CROSSREF.into(), read_only).await?,
    ))
}

/// Serve an empty catalog if the optional worker dependency or library is unavailable.
pub async fn run(read_only: bool) -> Result<()> {
    let (_child, library) = match timeout(Duration::from_secs(8), start(read_only)).await {
        Ok(Ok((child, library))) => (Some(child), Some(library)),
        _ => (None, None),
    };
    Bridge(library)
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
