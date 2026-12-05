#[cfg(all(feature = "cli", feature = "uki"))]
compile_error!("features \"cli\" and \"uki\" are mutually exclusive");

#[cfg(feature = "cli")]
use clap::Parser;
#[cfg(feature = "cli")]
use goldboot::cli::cmd::{Commands, RegistryArgs};
use std::process::ExitCode;

#[cfg(feature = "cli")]
#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct CommandLine {
    #[clap(subcommand)]
    command: Option<Commands>,

    #[clap(flatten)]
    registry: RegistryArgs,

    /// Run the GUI in fullscreen mode
    #[cfg(feature = "gui")]
    #[clap(long, num_args = 0)]
    fullscreen: bool,
}

pub fn main() -> ExitCode {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .ok();

    // UKI mode: Run fullscreen GUI with automatic environment checks and reboot
    #[cfg(feature = "uki")]
    return uki_main();

    // CLI mode
    #[cfg(all(feature = "cli", not(feature = "uki")))]
    return cli_main();

    #[cfg(not(any(feature = "cli", feature = "uki")))]
    {
        eprintln!("No features enabled. Build with --features cli or --features uki");
        ExitCode::FAILURE
    }
}

#[cfg(all(feature = "cli", not(feature = "uki")))]
fn cli_main() -> ExitCode {
    // Parse command line options before we configure logging so we can set the
    // default level
    let command_line = CommandLine::parse();

    // Configure logging
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // Dispatch command
    let registry = &command_line.registry;
    match command_line.command {
        Some(cmd @ Commands::Init { .. }) => goldboot::cli::cmd::init::run(cmd, registry),
        Some(cmd @ Commands::Build { .. }) => goldboot::cli::cmd::build::run(cmd, registry),
        Some(cmd @ Commands::Vm { .. }) => goldboot::cli::cmd::vm::run(cmd, registry),
        Some(cmd @ Commands::Image { .. }) => goldboot::cli::cmd::image::run(cmd, registry),
        Some(cmd @ Commands::Iso { .. }) => goldboot::cli::cmd::iso::run(cmd, registry),
        Some(cmd @ Commands::Deploy { .. }) => goldboot::cli::cmd::deploy::run(cmd, registry),
        Some(cmd @ Commands::Drift { .. }) => goldboot::cli::cmd::drift::run(cmd, registry),
        Some(cmd @ Commands::Install { .. }) => goldboot::cli::cmd::install::run(cmd, registry),
        Some(Commands::Lsp) => goldboot::cli::cmd::lsp::run(registry),
        None => {
            #[cfg(feature = "gui")]
            {
                let auth = match registry.auth() {
                    Ok(auth) => auth,
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                };
                goldboot::gui::run_gui(goldboot::gui::Options {
                    fullscreen: command_line.fullscreen,
                    registry: registry.registry.clone(),
                    auth,
                })
            }

            #[cfg(not(feature = "gui"))]
            {
                eprintln!("No command specified. Use --help for usage information.");
                eprintln!("Note: GUI requires building with --features gui");
                return ExitCode::FAILURE;
            }
        }
    }
}

#[cfg(feature = "uki")]
fn uki_main() -> ExitCode {
    use tracing::{debug, info};

    // Initialize logging for UKI mode
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    info!("Initializing UKI boot mode");

    goldboot::gui::run_gui(goldboot::gui::Options {
        fullscreen: true,
        registry: uki_registry(),
        auth: None,
    });

    debug!("Rebooting on GUI exit");

    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
    ExitCode::SUCCESS
}

/// The registry UKI mode shows: `goldboot.registry=` on the kernel command
/// line, then `$GOLDBOOT_REGISTRY`, then the default.
#[cfg(feature = "uki")]
fn uki_registry() -> String {
    std::fs::read_to_string("/proc/cmdline")
        .ok()
        .and_then(|cmdline| {
            cmdline
                .split_whitespace()
                .find_map(|arg| arg.strip_prefix("goldboot.registry="))
                .map(str::to_string)
        })
        .or_else(|| std::env::var("GOLDBOOT_REGISTRY").ok())
        .unwrap_or_else(|| goldboot::registry::DEFAULT_REGISTRY.to_string())
}
