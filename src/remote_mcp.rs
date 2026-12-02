//! Filter a hosted Streamable HTTP tool catalog for an explicit stdio MCP server.
use anyhow::{anyhow, bail, ensure, Result};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use rmcp::{
    model::*,
    service::{Peer, RequestContext, RunningService},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
    ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceExt,
};
use std::time::Duration;

pub(crate) struct Bridge {
    catalog: Catalog,
    upstream: Peer<RoleClient>,
    pub(crate) tools: Vec<Tool>,
}

pub(crate) type Upstream = RunningService<RoleClient, ClientConfig>;

#[derive(Clone, Copy)]
pub(crate) struct Catalog {
    pub name: &'static str,
    pub instructions: &'static str,
    pub allowed: &'static [&'static str],
    pub required: Option<&'static str>,
    pub unavailable: &'static str,
}

pub(crate) async fn connect(
    endpoint: &str,
    authorization: String,
    catalog: Catalog,
) -> Result<(Bridge, Upstream)> {
    let mut auth = HeaderValue::from_str(&authorization)
        .map_err(|_| anyhow!("invalid MCP authorization header"))?;
    auth.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, auth);
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|_| anyhow!("MCP HTTP client setup failed"))?;
    let transport = StreamableHttpClientTransport::with_client(
        client,
        StreamableHttpClientTransportConfig::with_uri(endpoint.to_owned())
            .reinit_on_expired_session(false)
            .max_sse_event_size(8 * 1024 * 1024),
    );
    let info = ClientConfig::default().with_protocol_version(ProtocolVersion::V_2025_06_18);
    let upstream = tokio::time::timeout(Duration::from_secs(30), info.serve(transport))
        .await
        .map_err(|_| anyhow!("remote MCP connection timed out"))?
        .map_err(|_| anyhow!("remote MCP connection failed; check API key and network access"))?;
    let loaded = tokio::time::timeout(Duration::from_secs(30), async {
        let mut tools = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let page = upstream
                .list_tools(Some(PaginatedRequestParams::default().with_cursor(cursor)))
                .await
                .map_err(|_| anyhow!("remote MCP tool discovery failed"))?;
            tools.extend(
                page.tools
                    .into_iter()
                    .filter(|t| catalog.allowed.contains(&t.name.as_ref())),
            );
            cursor = page.next_cursor;
            match &cursor {
                None => break,
                Some(c) if !seen.insert(c.clone()) => bail!("remote MCP repeated a tool cursor"),
                _ => {}
            }
        }
        ensure!(
            cursor.is_none(),
            "remote MCP tool discovery exceeded page limit"
        );
        ensure!(
            !tools.is_empty()
                && catalog
                    .required
                    .is_none_or(|name| tools.iter().any(|t| t.name == name)),
            catalog.unavailable
        );
        Ok(tools)
    })
    .await
    .map_err(|_| anyhow!("remote MCP tool discovery timed out"))
    .and_then(|v| v);
    let tools = match loaded {
        Ok(tools) => tools,
        Err(error) => {
            let _ = upstream.cancel().await;
            return Err(error);
        }
    };
    Ok((
        Bridge {
            catalog,
            upstream: upstream.peer().clone(),
            tools,
        },
        upstream,
    ))
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                self.catalog.name,
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(self.catalog.instructions)
    }
    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        if request.is_some_and(|r| r.cursor.is_some()) {
            return Err(McpError::invalid_params("Invalid cursor", None));
        }
        Ok(ListToolsResult {
            tools: self.tools.clone(),
            ..Default::default()
        })
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if !self.tools.iter().any(|t| t.name == request.name) {
            return Err(McpError::invalid_params("Unknown or disabled tool", None));
        }
        // Forward only the original tool name/arguments, not client task or request state.
        let mut clean = CallToolRequestParams::new(request.name);
        clean.arguments = request.arguments;
        tokio::select! {
            _ = context.ct.cancelled() => Err(McpError::internal_error("MCP request cancelled", None)),
            result = tokio::time::timeout(Duration::from_secs(180), self.upstream.call_tool_once(clean)) => {
                match result {
                    Ok(Ok(CallToolResponse::Complete(result))) => Ok(CallToolResponse::Complete(result)),
                    _ => Err(McpError::internal_error("remote MCP request failed or timed out; check the remote state before retrying", None)),
                }
            }
        }
    }
}

pub(crate) async fn serve(bridge: Bridge, upstream: Upstream) -> Result<()> {
    let result = async {
        let local = bridge
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|_| anyhow!("local MCP initialization failed"))?;
        local
            .waiting()
            .await
            .map_err(|_| anyhow!("local MCP stopped unexpectedly"))?;
        Ok(())
    }
    .await;
    let _ = upstream.cancel().await;
    result
}
