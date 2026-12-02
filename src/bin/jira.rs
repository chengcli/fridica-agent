#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    if std::env::args_os().len() != 1 {
        eprintln!("Usage: fridica-agent-jira (set ATLASSIAN_MCP_TOKEN and the personal token owner's JIRA_EMAIL on this worker)");
        return std::process::ExitCode::from(2);
    }
    match fridica_agent::jira::run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("fridica-agent-jira: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
