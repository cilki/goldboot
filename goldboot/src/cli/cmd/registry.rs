use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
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

    /// The environment variables that give these arguments to a `goldboot`
    /// started without them.
    pub fn env(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("GOLDBOOT_REGISTRY", Some(self.registry.as_str())),
            ("GOLDBOOT_REGISTRY_USERNAME", self.username.as_deref()),
            ("GOLDBOOT_REGISTRY_PASSWORD", self.password.as_deref()),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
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
pub fn pull(reference: &str, output: Option<PathBuf>, registry: &RegistryArgs) -> Result<()> {
    let image = RemoteImage::resolve(reference, registry)?;
    let output =
        output.unwrap_or_else(|| PathBuf::from(format!("{}-{}.gb", image.name, image.tag)));
    info!("Pulling {}:{}", image.name, image.tag);
    if let Err(e) = image.client.pull_to_file(&image.name, &image.tag, &output) {
        let _ = std::fs::remove_file(&output);
        return Err(e.context("Pull failed"));
    }
    println!(
        "Pulled {}:{} to {}",
        image.name,
        image.tag,
        output.display()
    );
    Ok(())
}

/// Upload a `.gb` file to the registry under the name and tag recorded in
/// its header.
pub fn push(file: &Path, registry: &RegistryArgs) -> Result<()> {
    let image = goldboot_image::ImageHandle::open(file)
        .with_context(|| format!("Failed to open {}", file.display()))?;
    let name = image.primary_header.name_str();
    let tag = image.primary_header.tag_str();

    let client = registry.client().context("Bad registry address")?;
    let handle = std::fs::File::open(file).context("Failed to open image")?;

    info!("Pushing {} ({} bytes)", file.display(), image.file_size);
    client
        .push_image(&name, &tag, handle, image.file_size)
        .context("Push failed")?;

    println!("Pushed {name}:{tag}");
    Ok(())
}
