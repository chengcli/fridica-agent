//! Register the shared library tools served by Scholar on the execution target.
use crate::{McpServer, Policy};

/// By default, expose only read access to library metadata.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Allow evidence-backed authorship proposals on workers with write access.
    pub allow_suggestions: bool,
    /// Enable article search with a separate, library-scoped reader token.
    pub semantic: bool,
}

/// Attach the installed `fridica-scholar-mcp` command without preapproving tools.
/// Rebuild this registration whenever the worker's policy changes.
pub fn scholar(command: impl Into<String>, policy: &Policy, options: Options) -> McpServer {
    let mut server = McpServer {
        name: "scholar".into(),
        command: command.into(),
        args: vec![],
        env_vars: vec!["SCHOLAR_URL".into(), "SCHOLAR_AGENT_TOKEN".into()],
        auto_approve: false,
    };
    if options.allow_suggestions && matches!(policy.mode.as_str(), "write" | "full") {
        server.args.push("--allow-suggestions".into());
    }
    if options.semantic {
        server.args.push("--semantic".into());
        server.env_vars.push("SCHOLAR_CONTENT_TOKEN".into());
    }
    server
}
