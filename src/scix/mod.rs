//! Agent registration for Scholar. Provider behavior lives in fridica-scholar.
pub use fridica_scholar::scix::{probe, ENDPOINT, INSTRUCTIONS, TOKEN_ENV};

/// Serve the same worker interface with the agent executable's version.
pub fn run() -> anyhow::Result<()> {
    fridica_scholar::scix::run_with_version(env!("CARGO_PKG_VERSION"))
}

/// Attach the installed fridica-agent-scix command to either backend.
pub fn scix(command: impl Into<String>) -> crate::McpServer {
    crate::McpServer {
        name: "scix".into(),
        command: command.into(),
        args: vec![],
        env_vars: vec![TOKEN_ENV.into()],
        auto_approve: false,
    }
}

#[cfg(test)]
mod tests;
