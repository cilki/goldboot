use crate::registry::protocol::BuildRequest;
use std::{path::PathBuf, process::ExitCode};

pub mod build;
pub mod deploy;
pub mod drift;
pub mod edit;
pub mod image;
pub mod init;
pub mod install;
pub mod iso;
pub mod lsp;
pub mod passphrase;
pub mod registry;
pub mod vm;

pub use passphrase::PassphraseArgs;
pub use registry::RegistryArgs;

/// Run a command, printing the error that ends it, if any.
pub fn run(command: Commands, registry: &RegistryArgs) -> ExitCode {
    let result = match command {
        Commands::Build {
            hold,
            clean,
            detach,
            tag,
            name,
            passphrase,
            file,
            path,
        } => build::run(
            &path,
            file.as_deref(),
            BuildRequest {
                name,
                tag,
                hold,
                clean,
                config: None,
            },
            detach,
            &passphrase,
            registry,
        ),
        Commands::Edit { path, passphrase } => edit::run(&path, &passphrase, registry),
        Commands::Vm { build, command } => vm::run(build, command, registry),
        Commands::Image { command } => image::run(command, registry),
        Commands::Iso { command } => iso::run(command, registry),
        Commands::Deploy {
            image,
            output,
            confirm,
            extend_fs,
            boot_entry,
        } => deploy::run(
            &image,
            std::path::Path::new(&output),
            confirm,
            extend_fs,
            boot_entry,
            registry,
        ),
        Commands::Drift { image, input } => drift::run(&image, &input, registry),
        Commands::Init {
            name,
            os,
            mimic_hardware: _,
        } => init::run(name, os, registry),
        Commands::Install {
            dest,
            include,
            dryrun,
            takeover,
        } => install::run(&dest, &include, dryrun, takeover, registry),
        Commands::Lsp => lsp::run(registry),
    };
    result.unwrap_or_else(|e| {
        eprintln!("{e:#}");
        ExitCode::FAILURE
    })
}

/// Delete each reference, reporting the ones that fail without stopping at
/// them.
fn delete_each(references: &[String], delete: impl Fn(&str) -> anyhow::Result<()>) -> ExitCode {
    let mut code = ExitCode::SUCCESS;
    for reference in references {
        if let Err(e) = delete(reference) {
            eprintln!("Failed to delete {reference}: {e:#}");
            code = ExitCode::FAILURE;
        }
    }
    code
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum Commands {
    /// Build a new image on the registry
    Build {
        /// Pause with the VM alive at `hold!()` markers and when a command
        /// fails, so it can be inspected and driven with `goldboot vm`
        #[clap(long, num_args = 0)]
        hold: bool,

        /// Delete any cached build state and start fresh
        #[clap(long, num_args = 0)]
        clean: bool,

        /// Return as soon as the build has started instead of following it.
        /// `goldboot vm logs --follow` picks it up later, as it does after
        /// Ctrl-C, which leaves the build running too.
        #[clap(short, long, num_args = 0)]
        detach: bool,

        /// Tag for the resulting image. Defaults to a UTC timestamp like
        /// 20260606T143022.
        #[clap(long)]
        tag: Option<String>,

        /// Build only the image with this name. Defaults to every image in
        /// the config.
        #[clap(long)]
        name: Option<String>,

        #[clap(flatten)]
        passphrase: PassphraseArgs,

        /// Config file to build, which may be anywhere in the context
        /// directory. Paths in a config are relative to the config itself.
        /// Defaults to goldboot.ron in the context directory.
        #[clap(short, long)]
        file: Option<String>,

        /// Context directory: what the registry gets to build from. Files
        /// that git ignores are left out.
        #[clap(index = 1, default_value = ".")]
        path: String,
    },

    /// Edit a config with its secrets decrypted. Opens it in $VISUAL or
    /// $EDITOR, and saves it with every secret encrypted. Helix and Neovim
    /// open it with the goldboot LSP.
    Edit {
        #[clap(flatten)]
        passphrase: PassphraseArgs,

        /// Config file, or the directory containing goldboot.ron
        #[clap(index = 1, default_value = ".")]
        path: PathBuf,
    },

    /// Inspect and drive the VM of a build
    Vm {
        /// Build ID. Defaults to the only active build, or else the most
        /// recent one.
        #[clap(long, global = true)]
        build: Option<String>,

        #[clap(subcommand)]
        command: VmCommands,
    },

    /// Manage images on the registry
    Image {
        #[clap(subcommand)]
        command: ImageCommands,
    },

    /// Manage the registry's library of install media, which configs
    /// reference as `Iso(url: "registry:<name>:<tag>")`
    Iso {
        #[clap(subcommand)]
        command: IsoCommands,
    },

    /// Write images to storage
    Deploy {
        /// Image reference `[<host>/]<name>[:<tag>]`, or the path of a `.gb`
        /// file. Tag defaults to the newest image with that name.
        #[clap(index = 1)]
        image: String,

        /// Output destination path
        #[clap(long)]
        output: String,

        /// Do not prompt for confirmation (be extremely careful with this)
        #[clap(long, num_args = 0)]
        confirm: bool,

        /// After writing, grow the trailing partition's filesystem to fill
        /// the device (ext2/3/4, Btrfs, XFS, F2FS and NTFS). No-op when output
        /// is a regular file.
        #[clap(long, num_args = 0)]
        extend_fs: bool,

        /// After writing, register an EFI boot entry pointing at the new
        /// disk's ESP and set BootNext. Only meaningful when deploying to
        /// the disk this machine boots from.
        #[clap(long, num_args = 0)]
        boot_entry: bool,
    },

    /// Check how much a device has drifted from an image
    Drift {
        /// Image reference `[<host>/]<name>[:<tag>]`, or the path of a `.gb`
        /// file. Tag defaults to the newest image with that name.
        #[clap(index = 1)]
        image: String,

        /// Device or file path to check
        #[clap(long)]
        input: String,
    },

    /// Initialize the current directory as a new goldboot project
    Init {
        /// New image name
        #[clap(long)]
        name: Option<String>,

        /// Base operating system(s). More than one makes a multiboot image.
        #[clap(long, requires = "name")]
        os: Option<Vec<String>>,

        // #[clap(long, num_args = 0)]
        // list: bool,
        /// Attempt to copy the configuration of the current hardware as closely
        /// as possible
        #[clap(long, num_args = 0)]
        mimic_hardware: bool,
    },

    /// Install goldboot to a boot partition.
    Install {
        /// Destination path (EFI system partition mount point). On one of this
        /// machine's own disks, goldboot gets a boot entry, which the next
        /// reboot uses. A removable drive boots goldboot on any machine.
        #[clap(long, default_value = "/boot")]
        dest: String,

        /// Optional images to include: references
        /// `[<host>/]<name>[:<tag>]` or paths of `.gb` files
        #[clap(long, value_enum)]
        include: Vec<String>,

        /// Never make any actual changes
        #[clap(long)]
        dryrun: bool,

        /// Write to EFI/BOOT/BOOTX64.EFI to take over default boot precedence
        #[clap(long)]
        takeover: bool,
    },

    /// Serve the goldboot LSP
    Lsp,
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum VmCommands {
    /// List builds
    List,

    /// Show the state of the build
    Status,

    /// Print the build log
    Logs {
        /// Skip this many lines
        #[clap(long, default_value_t = 0)]
        offset: usize,

        /// Keep following the build until it finishes or holds. Ctrl-C stops
        /// following and leaves the build running.
        #[clap(short, long, num_args = 0)]
        follow: bool,
    },

    /// Save a screenshot of the VM as a PNG
    Screenshot {
        /// Output file (defaults to ./screenshots/<hash>.png)
        #[clap(short, long)]
        output: Option<PathBuf>,

        /// Trim to a rectangle given as top,left,width,height
        #[clap(long)]
        rect: Option<String>,
    },

    /// Print the text on the VM's screen as OCR sees it
    Text,

    /// Print the VM's serial console output
    Serial {
        /// Skip this many bytes
        #[clap(long, default_value_t = 0)]
        offset: usize,

        /// Only print the last N lines
        #[clap(long)]
        tail: Option<usize>,
    },

    /// Type optional text, then press enter (`enter!`)
    Enter {
        #[clap(index = 1)]
        text: Option<String>,
    },

    /// Type text without pressing enter (`input!`)
    Input {
        #[clap(index = 1)]
        text: String,
    },

    /// Type optional text, then press tab (`tab!`)
    Tab {
        #[clap(index = 1)]
        text: Option<String>,
    },

    /// Press a key or chord such as f12, up, or ctrl+alt+delete (`key!`)
    Key {
        #[clap(index = 1)]
        chord: String,
    },

    /// Wait the given number of seconds (`wait!`)
    Wait {
        #[clap(index = 1)]
        seconds: u64,
    },

    /// Wait for text matching a regex to appear on screen (`wait_text_ocr!`)
    ///
    /// A space in the regex also matches where OCR sees none, or several.
    WaitOcr {
        #[clap(index = 1)]
        pattern: String,

        /// Give up after this many seconds
        #[clap(long, default_value_t = 120)]
        timeout: u64,
    },

    /// Wait for text matching a regex to appear on the serial console
    /// (`wait_text_serial!`)
    WaitSerial {
        #[clap(index = 1)]
        pattern: String,

        /// Give up after this many seconds
        #[clap(long, default_value_t = 120)]
        timeout: u64,
    },

    /// Wait for the screen to match a hash (`wait_screen!` /
    /// `wait_screen_rect!`)
    WaitScreen {
        #[clap(index = 1)]
        hash: String,

        /// Only compare a rectangle given as top,left,width,height
        #[clap(long)]
        rect: Option<String>,

        /// Give up after this many seconds
        #[clap(long, default_value_t = 120)]
        timeout: u64,
    },

    /// Save a snapshot of the VM that later builds resume from
    Checkpoint {
        #[clap(index = 1)]
        name: String,
    },

    /// Roll the VM back to a snapshot
    Restore {
        #[clap(index = 1)]
        name: String,
    },

    /// Print the steps sent to the held build as macros for a `build()`
    History,

    /// Resume a held build
    Continue {
        /// Re-run the command that failed instead of skipping it
        #[clap(long, num_args = 0)]
        retry: bool,

        /// Return immediately instead of following the build
        #[clap(long, num_args = 0)]
        detach: bool,
    },

    /// Stop the build and its VM
    Abort,
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum ImageCommands {
    /// List images on the registry
    List,

    /// Get detailed image info
    Info {
        /// Image reference: `[<host>/]<name>[:<tag>]`. Tag defaults to the
        /// newest image with that name.
        #[clap(index = 1)]
        image: String,
    },

    /// Delete images from the registry
    Delete {
        /// One or more image references: `[<host>/]<name>[:<tag>]`.
        #[clap(required = true)]
        images: Vec<String>,
    },

    /// Upload a `.gb` file to the registry
    Push {
        /// Path of the image file
        #[clap(index = 1)]
        file: PathBuf,
    },

    /// Download an image from the registry into a `.gb` file
    Pull {
        /// Image reference: `[<host>/]<name>[:<tag>]`. Tag defaults to the
        /// newest image with that name.
        #[clap(index = 1)]
        reference: String,

        /// Output file (defaults to ./<name>-<tag>.gb)
        #[clap(short, long)]
        output: Option<PathBuf>,
    },
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum IsoCommands {
    /// List the ISOs in the registry's library
    List,

    /// Show an ISO's size and SHA256, and how to reference it
    Info {
        /// ISO reference: `<name>:<tag>`
        #[clap(index = 1)]
        iso: String,
    },

    /// Upload an ISO to the registry's library
    Push {
        /// Path of the ISO file
        #[clap(index = 1)]
        file: PathBuf,

        /// Reference to store it as: `<name>:<tag>`, e.g.
        /// `windows-11:24h2-amd64`
        #[clap(index = 2)]
        iso: String,

        /// Replace an existing ISO with the same name and tag
        #[clap(long, num_args = 0)]
        replace: bool,
    },

    /// Delete ISOs from the registry's library
    Delete {
        /// One or more ISO references: `<name>:<tag>`
        #[clap(required = true)]
        isos: Vec<String>,
    },
}
