//! Agent registration for Scholar. Provider behavior lives in fridica-scholar.
pub use fridica_scholar::alphaxiv::{probe, ENDPOINT, INSTRUCTIONS, TOKEN_ENV};

/// Serve the same worker interface with the agent executable's version.
pub async fn run() -> anyhow::Result<()> {
    fridica_scholar::alphaxiv::run_with_version(env!("CARGO_PKG_VERSION")).await
}

/// Attach to Spec::mcp_servers for either backend. The command must name the
/// installed fridica-agent-alphaxiv binary on the execution target. No key values
/// are serialized; only the target-local environment variable name is forwarded.
pub fn alphaxiv(command: impl Into<String>) -> crate::McpServer {
    crate::McpServer {
        name: "alphaxiv".into(),
        command: command.into(),
        args: vec![],
        env_vars: vec![TOKEN_ENV.into()],
        auto_approve: false,
    }
}

#[cfg(test)]
mod tests;
