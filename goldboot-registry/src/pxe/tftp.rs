//! TFTP server for PXE clients.
//!
//! Every machine can request the same path, [`BOOT_FILE`]. TFTP requests carry
//! no MAC address, but the kernel knows the ones of machines on the networks
//! that this host is on. For machines that are behind a router, or if the
//! registry can't see the network (e.g. in a container), the DHCP server has to
//! hand out `<aa-bb-cc-dd-ee-ff>.efi` instead.

use super::{PxeError, PxeState};
use async_tftp::packet;
use async_tftp::server::Handler;
use goldboot_image::mac::MacAddress;
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::Arc,
};
use tracing::{info, warn};

/// The path that gives each machine its own image.
const BOOT_FILE: &str = "netboot.efi";

pub struct TftpHandler {
    state: Arc<PxeState>,
}

impl TftpHandler {
    pub fn new(state: Arc<PxeState>) -> Self {
        Self { state }
    }
}

/// Extract the MAC from a TFTP request path: optional leading `/` and
/// `uki/` prefix, optional `.efi` suffix, any supported MAC form between.
fn mac_from_path(path: &Path) -> Option<MacAddress> {
    let path = path.to_str()?;
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("uki/").unwrap_or(path);
    let path = path.strip_suffix(".efi").unwrap_or(path);
    path.parse().ok()
}

/// The MAC address of a machine on one of this host's networks.
fn mac_from_ip(ip: IpAddr) -> Option<MacAddress> {
    let table = std::fs::read_to_string("/proc/net/arp").ok()?;
    find_neighbor(&table, ip.to_canonical())
}

/// Look up an address in the kernel's ARP table, whose columns are the IP
/// address, hardware type, flags, MAC address, mask, and device.
fn find_neighbor(table: &str, ip: IpAddr) -> Option<MacAddress> {
    table.lines().skip(1).find_map(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        let [address, _, flags, mac, ..] = columns[..] else {
            return None;
        };
        // Without flags, the kernel is still waiting for an answer
        (address.parse() == Ok(ip) && flags != "0x0").then(|| mac.parse().ok())?
    })
}

impl Handler for TftpHandler {
    type Reader = futures_util::io::Cursor<Vec<u8>>;
    type Writer = futures_util::io::Sink;

    async fn read_req_open(
        &mut self,
        client: &SocketAddr,
        path: &Path,
    ) -> Result<(Self::Reader, Option<u64>), packet::Error> {
        // TFTP is served directly (it cannot sit behind the nginx front the
        // HTTP API expects), so log every request with the peer address.
        info!(client = %client, path = %path.display(), "TFTP read request");

        let mac = if path.to_str().map(|p| p.trim_start_matches('/')) == Some(BOOT_FILE) {
            let Some(mac) = mac_from_ip(client.ip()) else {
                warn!(
                    client = %client,
                    "The machine's MAC address is unknown; have DHCP give it <MAC address>.efi to boot"
                );
                return Err(packet::Error::FileNotFound);
            };
            mac
        } else if let Some(mac) = mac_from_path(path) {
            mac
        } else {
            warn!(client = %client, path = %path.display(), "There's no such file to boot");
            return Err(packet::Error::FileNotFound);
        };

        let state = self.state.clone();
        let ip = client.ip();
        let result = tokio::task::spawn_blocking(move || state.uki_for_mac(mac, ip))
            .await
            .map_err(|_| packet::Error::UnknownError)?;

        match result {
            Ok(bytes) => {
                let len = bytes.len() as u64;
                info!(client = %client, size = len, "Serving UKI");
                Ok((futures_util::io::Cursor::new(bytes), Some(len)))
            }
            Err(e @ PxeError::NoImage(_)) => {
                warn!(client = %client, error = %e, "TFTP request refused");
                Err(packet::Error::FileNotFound)
            }
            Err(e) => {
                warn!(client = %client, error = %e, "TFTP request failed");
                Err(packet::Error::Msg(e.to_string()))
            }
        }
    }

    async fn write_req_open(
        &mut self,
        client: &SocketAddr,
        path: &Path,
        _size: Option<u64>,
    ) -> Result<Self::Writer, packet::Error> {
        warn!(client = %client, path = %path.display(), "TFTP write request refused");
        Err(packet::Error::IllegalOperation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_from_path_accepts_expected_forms() {
        for path in [
            "aa-bb-cc-dd-ee-ff.efi",
            "/aa-bb-cc-dd-ee-ff.efi",
            "uki/AA:BB:CC:DD:EE:FF.efi",
            "aabbccddeeff",
        ] {
            assert_eq!(
                mac_from_path(Path::new(path)),
                Some(MacAddress([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])),
                "path '{path}'"
            );
        }
    }

    #[test]
    fn neighbors_are_found_in_the_arp_table() {
        let table = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.50     0x1         0x2         52:54:00:12:34:56     *        eth0
192.168.1.5      0x1         0x0         00:00:00:00:00:00     *        eth0
";
        let find = |ip: &str| find_neighbor(table, ip.parse().unwrap()).map(|m| m.to_string());
        assert_eq!(find("192.168.1.50").as_deref(), Some("52:54:00:12:34:56"));
        assert_eq!(find("192.168.1.5"), None);
        assert_eq!(find("192.168.1.51"), None);
    }

    #[test]
    fn mac_from_path_rejects_other_paths() {
        for path in ["", "boot.efi", "../../etc/passwd", "aa-bb-cc-dd-ee.efi"] {
            assert_eq!(mac_from_path(Path::new(path)), None, "path '{path}'");
        }
    }
}
