//! How many CPUs and how much memory a VM gets: what its config asks for,
//! reduced to what the machine the registry runs on can give.

use crate::builder::{
    options::vm::{Cpus, MIN_MEMORY_MIB, Memory},
    qemu::OsCategory,
};
use anyhow::Result;
use std::fmt;
use tracing::warn;

/// The CPUs and memory of a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmResources {
    pub cpus: u32,
    pub memory_mib: u64,
}

impl fmt::Display for VmResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} CPU{} and {}",
            self.cpus,
            if self.cpus == 1 { "" } else { "s" },
            format_mib(self.memory_mib)
        )
    }
}

fn format_mib(mib: u64) -> String {
    if mib % 1024 == 0 {
        format!("{}G", mib / 1024)
    } else {
        format!("{mib}M")
    }
}

impl VmResources {
    /// What a config asks for.
    pub fn requested(cpus: &Cpus, memory: &Memory) -> Result<Self> {
        Ok(Self {
            cpus: cpus.check()?,
            memory_mib: memory.mib()?,
        })
    }

    /// The defaults for an OS, for VMs that boot finished images, which
    /// don't record what they were built with.
    pub fn default_for(os_category: OsCategory) -> Self {
        let memory = match os_category {
            OsCategory::Windows => Memory::windows(),
            _ => Memory::default(),
        };
        Self::requested(&Cpus::default(), &memory).expect("the defaults are valid")
    }

    /// Reduce to what the host can give.
    pub fn fit(self, host: &HostResources) -> Self {
        Self {
            cpus: self.cpus.min(host.cpus).max(1),
            memory_mib: match host.spare_memory_mib() {
                Some(spare) => self.memory_mib.min(spare).max(MIN_MEMORY_MIB),
                None => self.memory_mib,
            },
        }
    }

    /// Reduce to what this machine can give, saying so when it's less than
    /// was asked for.
    pub fn fit_host(self) -> Self {
        let host = HostResources::detect();
        let fitted = self.fit(&host);
        if fitted != self {
            warn!("Using {fitted} instead of the requested {self}; {host}");
        }
        fitted
    }
}

/// The CPUs and memory of the machine the registry runs on.
#[derive(Clone, Copy, Debug)]
pub struct HostResources {
    pub cpus: u32,
    /// Unknown when /proc/meminfo can't be read
    pub memory_mib: Option<u64>,
}

impl fmt::Display for HostResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.memory_mib {
            Some(mib) => write!(
                f,
                "this machine has {} CPUs and {}",
                self.cpus,
                format_mib(mib)
            ),
            None => write!(f, "this machine has {} CPUs", self.cpus),
        }
    }
}

impl HostResources {
    pub fn detect() -> Self {
        Self {
            // Takes the CPUs the registry is limited to into account
            cpus: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1),
            memory_mib: std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|meminfo| parse_mem_total(&meminfo)),
        }
    }

    /// The most memory a VM gets, keeping some for the host: the larger of
    /// 2G and an eighth of its memory.
    fn spare_memory_mib(&self) -> Option<u64> {
        self.memory_mib
            .map(|total| total.saturating_sub((total / 8).max(2048)))
    }
}

/// MemTotal from /proc/meminfo, in MiB.
fn parse_mem_total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line
        .trim_start_matches("MemTotal:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kib / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(cpus: u32, memory_mib: Option<u64>) -> HostResources {
        HostResources { cpus, memory_mib }
    }

    fn resources(cpus: u32, memory_mib: u64) -> VmResources {
        VmResources { cpus, memory_mib }
    }

    #[test]
    fn fits_the_host() {
        let windows = VmResources::default_for(OsCategory::Windows);
        assert_eq!(windows, resources(4, 8192));
        assert_eq!(
            VmResources::default_for(OsCategory::Linux),
            resources(4, 4096)
        );

        // Room enough
        assert_eq!(windows.fit(&host(24, Some(32 * 1024))), windows);
        // 16G keeps 2G back
        assert_eq!(
            resources(8, 16384).fit(&host(4, Some(16384))),
            resources(4, 14336)
        );
        // 64G keeps an eighth back
        assert_eq!(
            resources(4, 65536).fit(&host(8, Some(65536))),
            resources(4, 57344)
        );
        // Never below the minimum
        assert_eq!(
            windows.fit(&host(1, Some(1024))),
            resources(1, MIN_MEMORY_MIB)
        );
        // Memory stays as asked when the host's is unknown
        assert_eq!(windows.fit(&host(2, None)), resources(2, 8192));
    }

    #[test]
    fn reads_mem_total() {
        let meminfo = "MemTotal:       32761396 kB\nMemFree:         1234 kB\n";
        assert_eq!(parse_mem_total(meminfo), Some(31993));
        assert_eq!(parse_mem_total("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn describes_resources() {
        assert_eq!(resources(1, 1536).to_string(), "1 CPU and 1536M");
        assert_eq!(resources(8, 16384).to_string(), "8 CPUs and 16G");
    }
}
