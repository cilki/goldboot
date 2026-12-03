//! TFTP server for PXE clients.
//!
//! The canonical request path is `<aa-bb-cc-dd-ee-ff>.efi` — TFTP requests
//! carry no MAC address, so the operator's DHCP server hands each host a
//! bootfile name containing its own MAC (e.g. dnsmasq per-host
//! `dhcp-boot`). See the registry README for a worked example.

use super::{PxeError, PxeState};
use async_tftp::packet;
use async_tftp::server::Handler;
use std::{net::SocketAddr, path::Path, sync::Arc};
use tracing::{info, warn};

/// `AsRef<[u8]>` view of shared UKI bytes, so the TFTP reader can serve a
/// cached UKI without copying it per request.
pub struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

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
fn mac_from_path(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("uki/").unwrap_or(path);
    let path = path.strip_suffix(".efi").unwrap_or(path);
    super::mapping::normalize_mac(path).ok()
}

impl Handler for TftpHandler {
    type Reader = futures_util::io::Cursor<SharedBytes>;
    type Writer = futures_util::io::Sink;

    async fn read_req_open(
        &mut self,
        client: &SocketAddr,
        path: &Path,
    ) -> Result<(Self::Reader, Option<u64>), packet::Error> {
        // TFTP is served directly (it cannot sit behind the nginx front the
        // HTTP API expects), so log every request with the peer address.
        info!(client = %client, path = %path.display(), "TFTP read request");

        let Some(mac) = mac_from_path(path) else {
            warn!(client = %client, path = %path.display(), "TFTP path is not a MAC address");
            return Err(packet::Error::FileNotFound);
        };

        let state = self.state.clone();
        let result = tokio::task::spawn_blocking(move || state.uki_for_mac(&mac))
            .await
            .map_err(|_| packet::Error::UnknownError)?;

        match result {
            Ok(bytes) => {
                let len = bytes.len() as u64;
                info!(client = %client, size = len, "Serving UKI");
                Ok((futures_util::io::Cursor::new(SharedBytes(bytes)), Some(len)))
            }
            Err(e @ (PxeError::NoMapping(_) | PxeError::ImageNotFound(_))) => {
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
                mac_from_path(Path::new(path)).as_deref(),
                Some("aa-bb-cc-dd-ee-ff"),
                "path '{path}'"
            );
        }
    }

    #[test]
    fn mac_from_path_rejects_other_paths() {
        for path in ["", "boot.efi", "../../etc/passwd", "aa-bb-cc-dd-ee.efi"] {
            assert_eq!(mac_from_path(Path::new(path)), None, "path '{path}'");
        }
    }
}
