use anyhow::{Result, bail};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};
use tracing::info;

use crate::registry::{Client, DEFAULT_REGISTRY, ImageRef};

/// How to reach the registry. Every command that involves images needs one;
/// an image reference that names a host overrides `--registry`.
#[derive(clap::Args, Debug, Clone)]
pub struct RegistryArgs {
    /// Registry address
    #[clap(long, global = true, env = "GOLDBOOT_REGISTRY", default_value = DEFAULT_REGISTRY)]
    pub registry: String,

    /// HTTP Basic Auth username (if your registry's proxy requires auth)
    #[clap(short = 'u', long, global = true, env = "GOLDBOOT_REGISTRY_USERNAME")]
    pub username: Option<String>,

    /// HTTP Basic Auth password
    #[clap(short = 'p', long, global = true, env = "GOLDBOOT_REGISTRY_PASSWORD")]
    pub password: Option<String>,
}

impl RegistryArgs {
    pub fn auth(&self) -> Result<Option<(String, String)>> {
        match (self.username.clone(), self.password.clone()) {
            (Some(u), Some(p)) => Ok(Some((u, p))),
            (None, None) => Ok(None),
            (Some(_), None) => bail!("--username given without --password"),
            (None, Some(_)) => bail!("--password given without --username"),
        }
    }

    /// A client for the configured registry.
    pub fn client(&self) -> Result<Client> {
        Client::new(&self.registry, self.auth()?)
    }

    /// A client for the registry holding the given image: the reference's own
    /// host if it names one, the configured registry otherwise.
    pub fn client_for(&self, r: &ImageRef) -> Result<Client> {
        match &r.host {
            Some(host) => Client::new(host, self.auth()?),
            None => self.client(),
        }
    }
}

/// An image on a registry, resolved to a concrete tag.
pub struct RemoteImage {
    pub client: Client,
    pub name: String,
    pub tag: String,
}

impl RemoteImage {
    /// Parse an image reference and resolve a missing tag to the newest
    /// image with that name.
    pub fn resolve(reference: &str, registry: &RegistryArgs) -> Result<Self> {
        let r = ImageRef::parse(reference)
            .map_err(|e| anyhow::anyhow!("invalid image reference '{reference}': {e}"))?;
        let client = registry.client_for(&r)?;
        let tag = client.resolve_tag(&r.name, r.tag.as_deref())?;
        Ok(Self {
            client,
            name: r.name,
            tag,
        })
    }
}

/// Download `<name>:<tag>` from the registry into a `.gb` file.
pub fn pull(reference: String, output: Option<PathBuf>, registry: &RegistryArgs) -> ExitCode {
    let image = match RemoteImage::resolve(&reference, registry) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let output =
        output.unwrap_or_else(|| PathBuf::from(format!("{}-{}.gb", image.name, image.tag)));
    info!("Pulling {}:{}", image.name, image.tag);
    if let Err(e) = image.client.pull_to_file(&image.name, &image.tag, &output) {
        eprintln!("Pull failed: {e}");
        let _ = std::fs::remove_file(&output);
        return ExitCode::FAILURE;
    }
    println!(
        "Pulled {}:{} to {}",
        image.name,
        image.tag,
        output.display()
    );
    ExitCode::SUCCESS
}

/// Upload a `.gb` file to the registry under the name and tag recorded in
/// its header.
pub fn push(file: &Path, registry: &RegistryArgs) -> ExitCode {
    let image = match goldboot_image::ImageHandle::open(file) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Failed to open {}: {e}", file.display());
            return ExitCode::FAILURE;
        }
    };
    let name = image.primary_header.name_str();
    let tag = image.primary_header.tag_str();

    let client = match registry.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Bad registry address: {e}");
            return ExitCode::FAILURE;
        }
    };
    let handle = match std::fs::File::open(file) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Failed to open image: {e}");
            return ExitCode::FAILURE;
        }
    };

    info!("Pushing {} ({} bytes)", file.display(), image.file_size);
    if let Err(e) = client.push_image(&name, &tag, handle, image.file_size) {
        eprintln!("Push failed: {e}");
        return ExitCode::FAILURE;
    }

    println!("Pushed {name}:{tag}");
    ExitCode::SUCCESS
}
