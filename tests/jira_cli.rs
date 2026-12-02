#![cfg(feature = "jira")]
use std::process::Command;

#[test]
fn server_reports_missing_worker_token_and_rejects_credential_arguments() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_fridica-agent-jira"))
            .env("ATLASSIAN_TOKEN", "ignored legacy token")
            .env_remove("ATLASSIAN_MCP_TOKEN")
            .args(args)
            .output()
            .unwrap()
    };
    let missing = run(&[]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("set ATLASSIAN_MCP_TOKEN"));

    let unexpected = run(&["--token", "private-test-value"]);
    assert_eq!(unexpected.status.code(), Some(2));
    assert!(unexpected.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&unexpected.stderr).contains("private-test-value"));
}
