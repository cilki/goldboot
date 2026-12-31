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
    let command_line = CommandLine::parse();

    // Goldboot's own warnings are for whoever runs it. They go to stderr,
    // because stdout has a command's output (and carries the LSP protocol).
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error,goldboot=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    exit_quietly_on_closed_stdout();

    // Dispatch command
    let registry = &command_line.registry;
    match command_line.command {
        Some(cmd) => goldboot::cli::cmd::run(cmd, registry),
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

/// End the process without a panic message when whatever reads its output is
/// gone (`goldboot image list | head -1`), with the status that a shell gives
/// a process killed by SIGPIPE.
///
/// `println!` panics then. Restoring the default action of SIGPIPE instead
/// would also end the process when a registry closes a connection.
#[cfg(all(feature = "cli", not(feature = "uki")))]
fn exit_quietly_on_closed_stdout() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let closed = info
            .payload_as_str()
            .is_some_and(|m| m.starts_with("failed printing to stdout: Broken pipe"));
        if closed {
            std::process::exit(128 + nix::libc::SIGPIPE);
        }
        default_hook(info);
    }));
}

#[cfg(feature = "uki")]
fn uki_main() -> ExitCode {
    use tracing::{debug, error, info};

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

    if let Err(e) = goldboot::gui::reboot() {
        error!("{e}");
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
