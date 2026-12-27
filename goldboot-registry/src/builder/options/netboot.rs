use crate::builder::prompt::Prompt;
use anyhow::{Context, Result, ensure};
use goldboot_image::mac::MacPattern;
use serde::{Deserialize, Serialize};

/// Netboots machines into the image, with their root filesystem on the
/// registry. Requires an unencrypted image.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Netboot {
    /// MAC addresses of the machines, where `*` stands for any octet and, at
    /// the end, for all that remain: `"52:54:00:12:34:56"`, `"52:54:00:*"` or
    /// `"*"`. If several images match a machine, it boots the one whose
    /// pattern is the most specific.
    pub macs: Vec<String>,
}

impl Netboot {
    pub fn patterns(&self) -> Result<Vec<MacPattern>> {
        ensure!(
            !self.macs.is_empty(),
            "netboot: `macs` is empty, so no machine would boot the image"
        );
        self.macs
            .iter()
            .map(|mac| mac.parse())
            .collect::<Result<_>>()
            .context("netboot")
    }
}

// Only configured in goldboot.ron
impl Prompt for Netboot {}
