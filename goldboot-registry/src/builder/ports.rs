//! Host ports for VMs. QEMU only binds its ports when it starts, which can be
//! long after they were chosen (install media is downloaded in between), so
//! chosen ports are reserved for as long as their VM may need them.

use anyhow::{Result, bail};
use rand::RngExt;
use std::{
    collections::HashSet,
    net::TcpListener,
    ops::Range,
    sync::{Mutex, PoisonError},
};

/// Ports for the VMs' displays. QEMU takes them as an offset from 5900.
pub const VNC_PORTS: Range<u16> = 5900..6000;

/// Ports forwarded to the VMs' agent or SSH server.
pub const SSH_PORTS: Range<u16> = 10000..11000;

/// The ports reserved in this process.
static RESERVED: Mutex<Option<HashSet<u16>>> = Mutex::new(None);

fn with_reserved<T>(f: impl FnOnce(&mut HashSet<u16>) -> T) -> T {
    let mut reserved = RESERVED.lock().unwrap_or_else(PoisonError::into_inner);
    f(reserved.get_or_insert_default())
}

/// A TCP port that no other VM of this registry gets until it's dropped.
#[derive(Debug)]
pub struct ReservedPort(u16);

impl ReservedPort {
    /// Reserve a random port of the range that nothing listens on.
    pub fn new(range: Range<u16>) -> Result<Self> {
        let count = range.len();
        let first = rand::rng().random_range(0..count);
        with_reserved(|reserved| {
            for port in range.clone().cycle().skip(first).take(count) {
                if !reserved.contains(&port) && TcpListener::bind(("0.0.0.0", port)).is_ok() {
                    reserved.insert(port);
                    return Ok(Self(port));
                }
            }
            bail!(
                "No free port from {} to {}: too many VMs are running",
                range.start,
                range.end - 1
            )
        })
    }

    pub fn get(&self) -> u16 {
        self.0
    }
}

impl Drop for ReservedPort {
    fn drop(&mut self) {
        with_reserved(|reserved| reserved.remove(&self.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_ports_are_not_given_out_twice() -> Result<()> {
        // Nothing listens on them, like on those of a build that's still
        // downloading its install media
        let range = 21000..21004;
        let mut ports = (0..4)
            .map(|_| ReservedPort::new(range.clone()))
            .collect::<Result<Vec<_>>>()?;
        let distinct: HashSet<u16> = ports.iter().map(ReservedPort::get).collect();
        assert_eq!(distinct.len(), 4);
        assert!(ReservedPort::new(range.clone()).is_err());

        let freed = ports.pop().unwrap().get();
        assert_eq!(ReservedPort::new(range)?.get(), freed);
        Ok(())
    }

    #[test]
    fn ports_in_use_are_skipped() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        assert!(ReservedPort::new(port..port + 1).is_err());
        Ok(())
    }
}
