use clap::Parser;
use goldboot_registry::cmd;

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct CommandLine {
    #[clap(flatten)]
    start: cmd::start::StartArgs,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = CommandLine::parse();

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(cmd::start::run(cli.start))?;

    Ok(())
}
