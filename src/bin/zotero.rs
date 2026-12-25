#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let read_only = match args.as_slice() {
        [] => false,
        [flag] if flag == "--read-only" => true,
        _ => anyhow::bail!("Usage: fridica-agent-zotero [--read-only]"),
    };
    fridica_agent::zotero::run(read_only).await
}
