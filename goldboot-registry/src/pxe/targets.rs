//! Which image each machine netboots, going by the MAC address patterns that
//! images carry from the `netboot` option of their configs.

use crate::storage::Storage;
use anyhow::Result;
use goldboot::registry::protocol::{ImageNetboot, NetbootConflict};
use goldboot_image::{
    ImageArch, ImageHandle,
    mac::{MacAddress, MacPattern},
};
use std::{cmp::Reverse, collections::HashSet};
use tracing::{info, warn};

/// An image that machines netboot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub tag: String,
    pub arch: ImageArch,
    pub timestamp: u64,
    pub macs: Vec<MacPattern>,
}

/// The images that machines netboot, the last one built first.
///
/// Only the newest build of an image counts, so that machines move on to it,
/// and stop netbooting an image whose config no longer says so.
pub struct Targets(Vec<Target>);

impl Targets {
    /// Find the targets among the images in the library.
    pub fn scan(storage: &Storage) -> Result<Self> {
        let mut images = Vec::new();
        for (name, tag) in storage.list()? {
            match ImageHandle::open(storage.image_path(&name, &tag)?) {
                Ok(image) => images.push(Target::new(&name, &tag, &image)),
                Err(e) => warn!(name, tag, "Skipping unreadable image: {e:#}"),
            }
        }
        Ok(Self::new(images))
    }

    /// Pick the targets out of all `images`, including those that aren't for
    /// netbooting.
    pub fn new(mut images: Vec<Target>) -> Self {
        images.sort_by(|a, b| {
            let key = |t: &Target| (Reverse(t.timestamp), t.name.clone(), Reverse(t.tag.clone()));
            key(a).cmp(&key(b))
        });
        let mut seen = HashSet::new();
        images.retain(|image| seen.insert((image.name.clone(), image.arch)));
        images.retain(|image| !image.macs.is_empty());
        Self(images)
    }

    /// The image that a machine boots: the one with the most specific pattern
    /// that matches, and of several, the one built last.
    pub fn find(&self, mac: MacAddress) -> Option<&Target> {
        let mut best: Option<(u32, &Target)> = None;
        for target in &self.0 {
            let matching = target.macs.iter().filter(|pattern| pattern.matches(mac));
            if let Some(specificity) = matching.map(MacPattern::specificity).max()
                && best.is_none_or(|(other, _)| specificity > other)
            {
                best = Some((specificity, target));
            }
        }
        best.map(|(_, target)| target)
    }

    /// The other images that are for some of the same machines, where only
    /// their age decides which is booted. A more specific pattern is meant to
    /// take precedence, so that's no conflict.
    fn conflicts(&self, name: &str, tag: &str) -> Vec<NetbootConflict> {
        let is_this = |t: &Target| t.name == name && t.tag == tag;
        let Some(position) = self.0.iter().position(is_this) else {
            return Vec::new();
        };
        let mut conflicts = Vec::new();
        for (i, other) in self.0.iter().enumerate().filter(|(i, _)| *i != position) {
            let mut macs = Vec::new();
            for a in &self.0[position].macs {
                for b in &other.macs {
                    if a.specificity() == b.specificity()
                        && let Some(both) = a.intersection(b)
                    {
                        macs.push(both.to_string());
                    }
                }
            }
            if !macs.is_empty() {
                conflicts.push(NetbootConflict {
                    image: format!("{}:{}", other.name, other.tag),
                    macs,
                    served: position < i,
                });
            }
        }
        conflicts
    }

    /// What there is to tell about netbooting an image with these patterns.
    pub fn status(&self, name: &str, tag: &str, macs: &[MacPattern]) -> Option<ImageNetboot> {
        (!macs.is_empty()).then(|| ImageNetboot {
            macs: macs.iter().map(ToString::to_string).collect(),
            superseded: !self.0.iter().any(|t| t.name == name && t.tag == tag),
            conflicts: self.conflicts(name, tag),
        })
    }

    /// Log a warning for each image that conflicts with one that was just added
    /// to the library.
    pub fn warn_about(storage: &Storage, name: &str, tag: &str) {
        match Self::scan(storage) {
            Ok(targets) => {
                for conflict in targets.conflicts(name, tag) {
                    warn!("Netboot conflict of {name}:{tag}: {conflict}");
                }
            }
            Err(e) => warn!("Failed to check for netboot conflicts: {e:#}"),
        }
    }

    /// Log which images are served to which machines, and every conflict once.
    pub fn log(&self) {
        for Target {
            name, tag, macs, ..
        } in &self.0
        {
            let macs: Vec<String> = macs.iter().map(ToString::to_string).collect();
            info!(image = %format!("{name}:{tag}"), macs = %macs.join(", "), "Serving image for netbooting");
            for conflict in self.conflicts(name, tag).iter().filter(|c| c.served) {
                warn!("Netboot conflict of {name}:{tag}: {conflict}");
            }
        }
    }
}

impl Target {
    pub fn new(name: &str, tag: &str, image: &ImageHandle) -> Self {
        let header = &image.primary_header;
        Self {
            name: name.to_string(),
            tag: tag.to_string(),
            arch: header.arch,
            timestamp: header.timestamp,
            macs: header.netboot_macs().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(name: &str, tag: &str, timestamp: u64, macs: &[&str]) -> Target {
        Target {
            name: name.to_string(),
            tag: tag.to_string(),
            arch: ImageArch::Amd64,
            timestamp,
            macs: macs.iter().map(|m| m.parse().unwrap()).collect(),
        }
    }

    fn find(targets: &Targets, mac: &str) -> Option<String> {
        let target = targets.find(mac.parse().unwrap())?;
        Some(format!("{}:{}", target.name, target.tag))
    }

    #[test]
    fn the_most_specific_pattern_wins() {
        let targets = Targets::new(vec![
            image("rescue", "v1", 9, &["*"]),
            image("web", "v1", 5, &["52:54:00:*"]),
            image("db", "v1", 1, &["52:54:00:00:00:01", "52:54:00:00:00:02"]),
        ]);
        assert_eq!(
            find(&targets, "52:54:00:00:00:02").as_deref(),
            Some("db:v1")
        );
        assert_eq!(
            find(&targets, "52:54:00:00:00:03").as_deref(),
            Some("web:v1")
        );
        assert_eq!(
            find(&targets, "aa:54:00:00:00:03").as_deref(),
            Some("rescue:v1")
        );
        // Which is how it's meant to be
        for name in ["rescue", "web", "db"] {
            assert!(targets.conflicts(name, "v1").is_empty(), "{name}");
        }
    }

    #[test]
    fn only_the_newest_build_of_an_image_counts() {
        let builds = vec![
            image("web", "v1", 1, &["aa:*"]),
            image("web", "v2", 2, &["bb:*"]),
        ];
        let targets = Targets::new(builds.clone());
        assert_eq!(find(&targets, "aa:00:00:00:00:00"), None);
        assert_eq!(
            find(&targets, "bb:00:00:00:00:00").as_deref(),
            Some("web:v2")
        );
        assert!(
            targets
                .status("web", "v1", &builds[0].macs)
                .unwrap()
                .superseded
        );
        assert!(
            !targets
                .status("web", "v2", &builds[1].macs)
                .unwrap()
                .superseded
        );

        // Even if it isn't for netbooting anymore
        let mut builds = builds;
        builds.push(image("web", "v3", 3, &[]));
        assert_eq!(find(&Targets::new(builds), "bb:00:00:00:00:00"), None);
    }

    #[test]
    fn ties_are_conflicts_that_the_last_build_wins() {
        let targets = Targets::new(vec![
            image("old", "v1", 1, &["aa:bb:*", "cc:*"]),
            image("new", "v1", 2, &["aa:bb:*", "dd:*"]),
        ]);
        assert_eq!(
            find(&targets, "aa:bb:00:00:00:00").as_deref(),
            Some("new:v1")
        );
        let conflict = |image: &str, served| NetbootConflict {
            image: image.to_string(),
            macs: vec!["aa:bb:*".to_string()],
            served,
        };
        assert_eq!(targets.conflicts("new", "v1"), [conflict("old:v1", true)]);
        assert_eq!(targets.conflicts("old", "v1"), [conflict("new:v1", false)]);
    }
}
