use crate::builder::prompt::{Prompt, Prompter};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// Number of virtual CPUs of the VM that builds the image. The registry gives
/// it fewer when the machine it runs on has fewer.
#[derive(Clone, Copy, Serialize, Deserialize, Debug, SmartDefault, PartialEq, Eq)]
pub struct Cpus(#[default(4)] pub u32);

impl Cpus {
    pub fn check(&self) -> Result<u32> {
        match self.0 {
            0 => bail!("The VM needs at least one CPU"),
            // The most QEMU's pc machine takes
            cpus if cpus > 255 => bail!("The VM can't have more than 255 CPUs, not {cpus}"),
            cpus => Ok(cpus),
        }
    }
}

/// Memory of the VM that builds the image (e.g. "8G"). The registry gives it
/// less when the machine it runs on can't spare that much.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault, PartialEq, Eq)]
pub struct Memory(#[default("4G".to_string())] pub String);

/// The least memory a VM is given.
pub const MIN_MEMORY_MIB: u64 = 512;

impl Memory {
    /// The default for Windows, whose Setup needs at least 4G.
    pub fn windows() -> Self {
        Memory("8G".to_string())
    }

    /// The amount in MiB. Units are binary, as QEMU takes them: "8G" is
    /// 8192 MiB, and a plain number is in MiB.
    pub fn mib(&self) -> Result<u64> {
        let invalid = || anyhow!("Invalid memory size '{}' (e.g. '8G', '512M')", self.0);
        let text = self.0.trim();
        let split = text
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(text.len());
        let (number, unit) = text.split_at(split);
        let number: f64 = number.parse().map_err(|_| invalid())?;
        let scale = match unit.trim().to_ascii_uppercase().as_str() {
            "" | "M" | "MB" | "MIB" => 1.0,
            "G" | "GB" | "GIB" => 1024.0,
            "T" | "TB" | "TIB" => 1024.0 * 1024.0,
            _ => return Err(invalid()),
        };
        let mib = (number * scale) as u64;
        if mib < MIN_MEMORY_MIB {
            bail!(
                "The VM needs at least {MIN_MEMORY_MIB}M of memory, not '{}'",
                self.0
            );
        }
        Ok(mib)
    }
}

// `goldboot init` writes the defaults without asking; they're edited in the
// config when they matter
impl Prompt for Cpus {
    fn prompt(&mut self, _prompter: &mut dyn Prompter) -> Result<()> {
        Ok(())
    }
}

impl Prompt for Memory {
    fn prompt(&mut self, _prompter: &mut dyn Prompter) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_sizes() {
        assert_eq!(Memory::default().mib().unwrap(), 4096);
        assert_eq!(Memory::windows().mib().unwrap(), 8192);
        assert_eq!(Memory("8GiB".into()).mib().unwrap(), 8192);
        assert_eq!(Memory("1536M".into()).mib().unwrap(), 1536);
        assert_eq!(Memory("512 MiB".into()).mib().unwrap(), 512);
        assert_eq!(Memory("1.5G".into()).mib().unwrap(), 1536);
        assert_eq!(Memory("2048".into()).mib().unwrap(), 2048);
        for bad in ["", "lots", "0", "256M", "G8", "8X", "1.2.3G"] {
            assert!(Memory(bad.into()).mib().is_err(), "{bad} accepted");
        }
    }

    #[test]
    fn cpu_counts() {
        assert_eq!(Cpus::default().check().unwrap(), 4);
        assert_eq!(Cpus(255).check().unwrap(), 255);
        assert!(Cpus(0).check().is_err());
        assert!(Cpus(256).check().is_err());
    }
}
