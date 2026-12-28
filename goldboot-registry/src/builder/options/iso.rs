use crate::builder::{
    prompt::{Prompt, Prompter},
    sources::{Checksum, http_get},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;
use url::Url;
use validator::Validate;

/// Use an ISO image as a source.
#[derive(Clone, Serialize, Deserialize, Validate, Debug)]
pub struct Iso {
    /// The installation media URL: http, https, file (on the registry host),
    /// or `registry:<name>:<tag>` for an ISO in the registry's library
    pub url: Url,

    /// A hash of the installation media
    pub checksum: Option<String>,
}

impl Iso {
    /// The ISO at a URL, with its SHA256 in hex.
    pub fn with_sha256(url: &str, sha256: &str) -> Result<Self> {
        Ok(Iso {
            url: url.parse()?,
            checksum: Some(format!("sha256:{sha256}")),
        })
    }

    /// The ISO at a URL, with the SHA256 that the checksum file at `sums_url`
    /// has for it.
    pub fn listed_in(url: &str, sums_url: &str) -> Result<Self> {
        let sums = http_get(sums_url)?.text()?;
        let hash = find_hash(&sums, url.rsplit('/').next().unwrap_or(url))
            .with_context(|| format!("No checksum of {url} in {sums_url}"))?;
        Self::with_sha256(url, hash)
    }

    /// The ISO of the newest version listed in the `SHA256SUMS` of a directory
    /// on a mirror, out of those named `<prefix><version><suffix>`.
    pub fn newest(directory: &str, prefix: &str, suffix: &str) -> Result<Self> {
        Self::newest_in(directory, "SHA256SUMS", prefix, suffix)
    }

    /// Like [`Self::newest`], for a directory whose checksums are in a file of
    /// another name.
    pub fn newest_in(directory: &str, sums_file: &str, prefix: &str, suffix: &str) -> Result<Self> {
        let sums = http_get(&format!("{directory}/{sums_file}"))?.text()?;
        let (hash, filename) = find_newest(&sums, prefix, suffix)
            .with_context(|| format!("No {prefix}*{suffix} listed in {directory}/{sums_file}"))?;
        info!(filename, "Using the latest point release");
        Self::with_sha256(&format!("{directory}/{filename}"), hash)
    }
}

/// The hash and name of each file in a `SHA256SUMS`, whose lines are either
/// `<hash>  <name>` or `SHA256 (<name>) = <hash>`.
fn parse_sums(sums: &str) -> impl Iterator<Item = (&str, &str)> {
    sums.lines()
        .filter_map(|line| match line.strip_prefix("SHA256 (") {
            Some(line) => {
                let (filename, hash) = line.split_once(") = ")?;
                Some((hash.trim(), filename))
            }
            None => {
                let (hash, filename) = line.split_once(char::is_whitespace)?;
                Some((hash, filename.trim_start_matches([' ', '*'])))
            }
        })
        .filter(|(hash, _)| hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The hash of a file in a `SHA256SUMS`.
fn find_hash<'a>(sums: &'a str, filename: &str) -> Option<&'a str> {
    parse_sums(sums).find_map(|(hash, name)| (name == filename).then_some(hash))
}

/// The hash and name of the newest `<prefix><version><suffix>` in a
/// `SHA256SUMS`. Files with something other than a version there, like Debian's
/// variants (`debian-edu-13.8.0-...`), don't count.
fn find_newest<'a>(sums: &'a str, prefix: &str, suffix: &str) -> Option<(&'a str, &'a str)> {
    parse_sums(sums)
        .filter_map(|(hash, filename)| {
            let version = filename.strip_prefix(prefix)?.strip_suffix(suffix)?;
            let version: Vec<u32> = version
                .split('.')
                .map(|n| n.parse().ok())
                .collect::<Option<_>>()?;
            Some((version, (hash, filename)))
        })
        .max()
        .map(|(_, file)| file)
}

impl Prompt for Iso {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let url = loop {
            match prompter
                .input(
                    "ISO URL (or registry:<name>:<tag> for an ISO in the registry)",
                    Some(self.url.as_str()),
                    false,
                )?
                .parse::<Url>()
            {
                Ok(url) => break url,
                Err(e) => prompter.notify(&format!("Invalid URL: {e}")),
            }
        };
        // The default comes with its checksum
        if url == self.url && self.checksum.is_some() {
            return Ok(());
        }
        self.url = url;

        self.checksum = loop {
            let checksum = prompter.input(
                "ISO checksum (e.g. sha256:..., leave blank to skip)",
                None,
                true,
            )?;
            if checksum.is_empty() {
                break None;
            }
            match Checksum::parse(&checksum) {
                Ok(_) => break Some(checksum),
                Err(e) => prompter.notify(&e.to_string()),
            }
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::prompt::ReplayPrompter;
    use goldboot::registry::protocol::PromptAnswer;

    #[test]
    fn the_default_iso_keeps_its_checksum() -> Result<()> {
        let default = Iso::with_sha256("https://example.com/default.iso", "abc")?;
        let prompt = |answers: &[&str]| {
            let mut iso = default.clone();
            let answers = answers.iter().map(|a| PromptAnswer::Text(a.to_string()));
            let mut prompter = ReplayPrompter::new(answers.collect());
            let result = iso.prompt(&mut prompter);
            (iso.url.to_string(), iso.checksum, result.is_ok())
        };

        let (url, checksum, done) = prompt(&["https://example.com/default.iso"]);
        assert!(done);
        assert_eq!(url, "https://example.com/default.iso");
        assert_eq!(checksum.as_deref(), Some("sha256:abc"));

        // It says nothing about another ISO
        let (url, checksum, done) = prompt(&["https://example.com/other.iso", ""]);
        assert!(done);
        assert_eq!(url, "https://example.com/other.iso");
        assert_eq!(checksum, None);

        // A checksum that no build would take is asked for again
        let other = "https://example.com/other.iso";
        assert!(!prompt(&[other, "abc"]).2);
        let (_, checksum, done) = prompt(&[other, "abc", "sha256:def"]);
        assert!(done);
        assert_eq!(checksum.as_deref(), Some("sha256:def"));
        Ok(())
    }

    #[test]
    fn newest_version_is_found_among_variants() {
        let sums = "\
cd4462c06aa8892e692c0c4b9c17802f38c8ab8690e85cbfb5ccaa5956e9af17  debian-edu-12.15.0-amd64-netinst.iso
f38c6942279c05c2ae6d4a4ac81c868bb65a578ee5cbd8cea49009f10c20b262  debian-12.15.0-amd64-netinst.iso
47a85c1cecb0fd1f8b2a93eaa5b0eb851a7aaf8688fe496fac6eb433c44e5b88  debian-mac-12.15.0-amd64-netinst.iso
";
        assert_eq!(
            find_newest(sums, "debian-", "-amd64-netinst.iso"),
            Some((
                "f38c6942279c05c2ae6d4a4ac81c868bb65a578ee5cbd8cea49009f10c20b262",
                "debian-12.15.0-amd64-netinst.iso"
            ))
        );

        let sums = "\
c3514bf0056180d09376462a7a1b4f213c1d6e8ea67fae5c25099c6fd3d8274b *ubuntu-24.04.3-live-server-amd64.iso
dba22b48348731494e4ce3925c1b1f458c62375c3f12419fc5e144542f765756 *ubuntu-24.04.10-live-server-arm64+largemem.iso
97f3d7ffb032c3eb3b23d2c8be9cc76e60c2c1f2c0146ba5ba9fe01cafae0fd8 *ubuntu-24.04.5-live-server-amd64.iso
2ee2163c9b901ff5926400e80759088ff3b879982a3956c02100495b489fd555 *ubuntu-24.04.10-live-server-arm64.iso
e907d92eeec9df64163a7e454cbc8d7755e8ddc7ed42f99dbc80c40f1a138433 *ubuntu-24.04-live-server-amd64.iso
";
        let newest = |suffix| find_newest(sums, "ubuntu-", suffix).map(|(_, f)| f);
        assert_eq!(
            newest("-live-server-amd64.iso"),
            Some("ubuntu-24.04.5-live-server-amd64.iso")
        );
        assert_eq!(
            newest("-live-server-arm64.iso"),
            Some("ubuntu-24.04.10-live-server-arm64.iso")
        );
        assert_eq!(newest("-live-server-riscv64.iso"), None);
    }

    #[test]
    fn bsd_style_sums_are_read() {
        let sums = "\
# Rocky-9.9-x86_64-boot.iso: 1326120960 bytes
SHA256 (Rocky-9-latest-x86_64-boot.iso) = 2fda244142dcf746dcbfb476acd66f3ca757081edfa560f907c125142c47617c
SHA256 (Rocky-9.9-20261112.0-x86_64-boot.iso) = ee3bc77985bb695b6701ce5ad7346f6e749f09b81790858bd115636e7b8368ef
SHA256 (Rocky-9.9-x86_64-boot.iso) = 2fda244142dcf746dcbfb476acd66f3ca757081edfa560f907c125142c47617c
SHA256 (Rocky-9.9-x86_64-boot.torrent) = 8b5da662e5f5663eef8a277caa5e513546800a2361ab391a415629cdb0d4c9fe
";
        assert_eq!(
            find_newest(sums, "Rocky-", "-x86_64-boot.iso"),
            Some((
                "2fda244142dcf746dcbfb476acd66f3ca757081edfa560f907c125142c47617c",
                "Rocky-9.9-x86_64-boot.iso"
            ))
        );
        assert_eq!(
            find_hash(sums, "Rocky-9.9-20261112.0-x86_64-boot.iso"),
            Some("ee3bc77985bb695b6701ce5ad7346f6e749f09b81790858bd115636e7b8368ef")
        );
        assert_eq!(find_hash(sums, "Rocky-9.9-aarch64-boot.iso"), None);
    }
}
