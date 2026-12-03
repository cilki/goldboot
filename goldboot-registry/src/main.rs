use clap::Parser;
use goldboot_registry::{builds::BuildLogLayer, cmd};
use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct CommandLine {
    #[clap(flatten)]
    start: cmd::start::StartArgs,
}

fn main() -> anyhow::Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    // Besides the registry's own log, events from build threads are copied
    // into per-build logs that clients can read.
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(env_filter))
        .with(BuildLogLayer.with_filter(tracing_subscriber::filter::LevelFilter::DEBUG))
        .init();

    let cli = CommandLine::parse();

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(cmd::start::run(cli.start))?;

    Ok(())
}
