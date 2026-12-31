use anyhow::{Context, Result, bail};
use goldboot_image::{ImageHandle, Manifest};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tracing::info;

use crate::registry::{Client, DEFAULT_REGISTRY, ImageRef, host_without_scheme};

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

    /// The `--registry` option that a command needs to reach this registry, or
    /// nothing if it would by default. Credentials are left out.
    pub fn option(&self) -> String {
        let default = std::env::var("GOLDBOOT_REGISTRY");
        if self.registry == default.as_deref().unwrap_or(DEFAULT_REGISTRY) {
            String::new()
        } else {
            format!(" --registry {}", self.registry)
        }
    }

    /// A client for the configured registry.
    pub fn client(&self) -> Result<Client> {
        Client::new(&self.registry, self.auth()?)
    }

    /// The configured registry as the host of an image reference, which is
    /// how `goldboot image list` shows it.
    pub fn host(&self) -> &str {
        host_without_scheme(self.registry.trim()).trim_end_matches('/')
    }

    /// A client for the registry holding the given image: the reference's own
    /// host if it names one, the configured registry otherwise. That's also the
    /// one meant by its own host without a scheme, which may not be HTTPS.
    pub fn client_for(&self, r: &ImageRef) -> Result<Client> {
        match &r.host {
            Some(host) if host != self.host() => Client::new(host, self.auth()?),
            _ => self.client(),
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

    /// The size of the image's `.gb` file.
    pub fn file_size(&self) -> Result<u64> {
        self.client
            .list_images()?
            .into_iter()
            .find(|e| e.name == self.name && e.tag == self.tag)
            .map(|e| e.file_size)
            .with_context(|| format!("no image {}:{} in the registry", self.name, self.tag))
    }
}

/// The manifest of an image that's a `.gb` file on this machine or, otherwise,
/// on a registry, and where it is on the registry in that case.
pub(super) fn open_manifest(
    image: &str,
    registry: &RegistryArgs,
) -> Result<(Manifest, Option<RemoteImage>)> {
    let open = || -> Result<_> {
        if Path::new(image).is_file() {
            return Ok((ImageHandle::open(image)?.load(None)?, None));
        }
        let remote = RemoteImage::resolve(image, registry)?;
        let manifest = remote.client.fetch_manifest(&remote.name, &remote.tag)?;
        Ok((manifest, Some(remote)))
    };
    open().with_context(|| format!("Failed to open image '{image}'"))
}

/// Create the file at `output` with `write`, or replace it, only once `write`
/// has succeeded. Until then, whatever was there stays as it was.
pub(super) fn write_file(output: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let dir = match output.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let partial = tempfile::Builder::new()
        .prefix(".goldboot-")
        // The permissions of any new file, which the umask restricts
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)
        .with_context(|| format!("Failed to create a file in {}", dir.display()))?;
    write(partial.path())?;
    partial
        .persist(output)
        .with_context(|| format!("Failed to write {}", output.display()))?;
    Ok(())
}

/// Download `<name>:<tag>` from the registry into a `.gb` file.
pub fn pull(reference: &str, output: Option<PathBuf>, registry: &RegistryArgs) -> Result<()> {
    let image = RemoteImage::resolve(reference, registry)?;
    let output =
        output.unwrap_or_else(|| PathBuf::from(format!("{}-{}.gb", image.name, image.tag)));
    info!("Pulling {}:{}", image.name, image.tag);
    write_file(&output, |partial| {
        image.client.pull_to_file(&image.name, &image.tag, partial)
    })
    .context("Pull failed")?;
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
    let image =
        ImageHandle::open(file).with_context(|| format!("Failed to open {}", file.display()))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_reach_the_registry_they_name() -> Result<()> {
        let args = |registry: &str| RegistryArgs {
            registry: registry.to_string(),
            username: None,
            password: None,
        };
        let address = |registry: &str, reference: &str| -> Result<String> {
            let client = args(registry).client_for(&ImageRef::parse(reference)?)?;
            Ok(client.address())
        };

        // As `goldboot image list` shows them
        for registry in ["http://lan:3000", "https://lan", "http://lan/goldboot"] {
            let typed = format!("{registry}/");
            let listed = ImageRef::new("image").with_host(args(&typed).host());
            assert_eq!(address(&typed, &listed.to_string())?, registry);
            assert_eq!(address(&typed, "image")?, registry);
        }

        // Another registry, and another scheme than the configured one's
        let registry = "http://lan:3000";
        assert_eq!(address(registry, "lan/image")?, "https://lan");
        assert_eq!(
            address(registry, "https://lan:3000/image")?,
            "https://lan:3000"
        );
        Ok(())
    }

    #[test]
    fn a_file_is_only_replaced_once_written() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("image.gb");
        let files = || std::fs::read_dir(dir.path()).unwrap().count();

        // Nothing is left behind by a failure
        let fail = |partial: &Path| {
            std::fs::write(partial, "half")?;
            anyhow::bail!("connection lost")
        };
        assert!(write_file(&output, fail).is_err());
        assert_eq!(files(), 0);

        write_file(&output, |partial| Ok(std::fs::write(partial, "first")?))?;
        assert_eq!(std::fs::read_to_string(&output)?, "first");

        // Nor does one touch the file that was there
        assert!(write_file(&output, fail).is_err());
        assert_eq!(std::fs::read_to_string(&output)?, "first");

        write_file(&output, |partial| Ok(std::fs::write(partial, "second")?))?;
        assert_eq!(std::fs::read_to_string(&output)?, "second");
        assert_eq!(files(), 1);
        Ok(())
    }
}
