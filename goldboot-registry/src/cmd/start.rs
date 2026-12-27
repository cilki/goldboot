//! `start` command — serve the HTTP API (and optionally PXE/TFTP).
//!
//! The HTTP server intentionally does not terminate TLS or perform any
//! authentication. Operators are expected to put nginx (or another reverse
//! proxy) in front of it to handle both. See the project README. This
//! matters all the more because the API runs builds: whoever can reach it
//! can run VMs and (through pre-steps) commands on this host, which is why
//! the default bind address is loopback. The TFTP
//! server (when enabled with `--pxe`) is served directly — TFTP cannot sit
//! behind an HTTP proxy — so every request is logged with its peer address.

use crate::{
    api,
    builder::VmConfig,
    builds::BuildManager,
    isos::IsoLibrary,
    pxe::{PxeState, RootAddress, nvme, targets::Targets},
    storage::Storage,
    vms::VmManager,
};
use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use clap::Args;
use goldboot_image::ImageArch;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tower_http::{
    limit::RequestBodyLimitLayer, set_header::SetResponseHeaderLayer, trace::TraceLayer,
};
use tracing::{info, warn};

pub const DEFAULT_MAX_UPLOAD: u64 = 32 * 1024 * 1024 * 1024;

#[derive(Args, Debug)]
pub struct StartArgs {
    /// Address to bind. Only widen this beyond loopback when an
    /// authenticating reverse proxy sits in front: the API can run builds.
    #[clap(long, default_value = "127.0.0.1:3000")]
    pub bind: String,

    /// Directory where images, the ISO library, and build state are stored.
    #[clap(long, default_value = "/var/lib/goldboot-registry")]
    pub data_dir: PathBuf,

    /// Disable virtual machine acceleration for builds even when available
    #[clap(long, num_args = 0)]
    pub no_accel: bool,

    /// UEFI firmware for build VMs, as [ARCH=]CODE[,VARS]; a bare path means
    /// amd64. Without VARS, CODE is a combined image. Repeat for more
    /// architectures. By default, firmware is found through the QEMU firmware
    /// descriptors installed by QEMU and the distribution's edk2 packages.
    #[clap(long, value_name = "[ARCH=]CODE[,VARS]")]
    pub ovmf_path: Vec<String>,

    /// goldboot.efi to embed as the chain-loader in multiboot images. Falls
    /// back to $GOLDBOOT_EFI, then <data-dir>/goldboot.efi.
    #[clap(long)]
    pub goldboot_efi: Option<PathBuf>,

    /// Maximum upload size in bytes (default 32 GiB).
    #[clap(long, default_value_t = DEFAULT_MAX_UPLOAD)]
    pub max_upload_size: u64,

    /// Netboot machines into the images that have a `netboot` option for them:
    /// runs a TFTP server, an NVMe/TCP server for their root filesystems, and
    /// the /v1/pxe API.
    #[clap(long)]
    pub pxe: bool,

    /// UDP bind address for the TFTP server. PXE firmware always dials
    /// port 69, so production deployments must bind it (grant
    /// CAP_NET_BIND_SERVICE or run in a container with -p 69:69/udp).
    #[clap(long, default_value = "0.0.0.0:69")]
    pub tftp_bind: String,

    /// TCP bind address for the NVMe/TCP server, which netbooted machines get
    /// their root filesystem from.
    #[clap(long, default_value = "0.0.0.0:4420")]
    pub nvme_bind: SocketAddr,

    /// Address netbooted machines reach the NVMe/TCP server at. Defaults to
    /// the address of this host they booted from, which is wrong when the
    /// registry is in a container or its HTTP API is behind a proxy.
    #[clap(long, value_name = "IP:PORT")]
    pub nvme_address: Option<SocketAddr>,

    /// systemd-boot EFI stub used to assemble UKIs, as [ARCH=]PATH; a bare
    /// path means amd64. Repeat for more architectures, e.g.
    /// --pxe-stub /usr/lib/systemd/boot/efi/linuxx64.efi.stub
    /// --pxe-stub arm64=/usr/lib/systemd/boot/efi/linuxaa64.efi.stub
    #[clap(long = "pxe-stub", value_name = "[ARCH=]PATH")]
    pub pxe_stub: Vec<String>,
}

/// Parse a `[ARCH=]PATH` stub argument; a bare path means amd64.
fn parse_stub_arg(arg: &str) -> Result<(ImageArch, PathBuf)> {
    match arg.split_once('=') {
        Some((arch, path)) => {
            let arch = ImageArch::try_from(arch.to_string())
                .with_context(|| format!("in --pxe-stub '{arg}'"))?;
            Ok((arch, PathBuf::from(path)))
        }
        None => Ok((ImageArch::Amd64, PathBuf::from(arg))),
    }
}

pub async fn run(args: StartArgs) -> Result<()> {
    let bind: SocketAddr = args
        .bind
        .parse()
        .with_context(|| format!("invalid bind address '{}'", args.bind))?;
    let data_dir = args.data_dir.clone();
    let storage = Arc::new(Storage::new(args.data_dir)?);
    let isos = Arc::new(IsoLibrary::new(&data_dir)?);
    let max_upload = args.max_upload_size as usize;
    let vm_config = Arc::new(VmConfig {
        no_accel: args.no_accel,
        firmware: args
            .ovmf_path
            .iter()
            .map(|arg| crate::builder::ovmf::parse_override(arg))
            .collect::<Result<_>>()?,
        goldboot_efi: args.goldboot_efi,
    });
    let builds = BuildManager::new(&data_dir, storage.clone(), isos.clone(), vm_config.clone())?;
    let vms = VmManager::new(&data_dir, storage.clone(), vm_config)?;

    let pxe_state = if args.pxe {
        let stubs = args
            .pxe_stub
            .iter()
            .map(|arg| parse_stub_arg(arg))
            .collect::<Result<Vec<_>>>()?;
        if stubs.is_empty() {
            warn!(
                "--pxe enabled without any --pxe-stub; every netboot request \
                 will fail until a stub is configured"
            );
        }
        Targets::scan(&storage)?.log();
        Some(Arc::new(PxeState::new(
            storage.clone(),
            stubs,
            match args.nvme_address {
                Some(address) => RootAddress::Fixed(address),
                None => RootAddress::Port(args.nvme_bind.port()),
            },
        )?))
    } else {
        None
    };

    let mut app: Router = Router::new()
        .route("/v1/images", get(api::images::list))
        .route(
            "/v1/images/{name}/tags/{tag}/manifest",
            get(api::images::manifest),
        )
        .route(
            "/v1/images/{name}/tags/{tag}/clusters",
            // axum's own limit of 2 MB is too low for the ranges of a large
            // disk that changed all over
            post(api::images::clusters).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/v1/images/{name}/tags/{tag}/screenshot",
            get(api::images::screenshot),
        )
        .route(
            "/v1/images/{name}/tags/{tag}",
            get(api::images::pull)
                .put(api::images::push)
                .delete(api::images::delete),
        )
        .merge(api::isos::router())
        .merge(api::builds::router())
        .merge(api::vms::router())
        .merge(api::os::router());
    if let Some(pxe) = &pxe_state {
        app = app
            .merge(api::pxe::router())
            .layer(axum::Extension(pxe.clone()));
    }
    let app = app
        .layer(SetResponseHeaderLayer::overriding(
            axum::http::header::SERVER,
            axum::http::HeaderValue::from_static("goldboot-registry"),
        ))
        .layer(RequestBodyLimitLayer::new(max_upload))
        .layer(TraceLayer::new_for_http())
        .layer(axum::Extension(storage.clone()))
        .layer(axum::Extension(isos))
        .layer(axum::Extension(builds))
        .layer(axum::Extension(vms));

    info!(
        addr = %bind,
        "Starting HTTP server"
    );
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let http = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );

    match pxe_state {
        None => {
            http.await?;
            bail!("server exited");
        }
        Some(pxe) => {
            let tftp_bind: SocketAddr = args
                .tftp_bind
                .parse()
                .with_context(|| format!("invalid TFTP bind address '{}'", args.tftp_bind))?;
            // Build (and thus bind) before select! so a permission error on
            // port 69 fails startup loudly instead of racing the HTTP task.
            let tftpd = async_tftp::server::TftpServerBuilder::with_handler(
                crate::pxe::tftp::TftpHandler::new(pxe),
            )
            .bind(tftp_bind)
            .build()
            .await
            .with_context(|| format!("bind TFTP server on {tftp_bind}"))?;
            info!(addr = %tftp_bind, "Starting TFTP server");
            let nvme_listener = tokio::net::TcpListener::bind(args.nvme_bind)
                .await
                .with_context(|| format!("bind NVMe/TCP server on {}", args.nvme_bind))?;
            info!(addr = %args.nvme_bind, "Starting NVMe/TCP server");
            let disks = Arc::new(nvme::Disks::new(storage));

            tokio::select! {
                result = http => {
                    result?;
                    bail!("HTTP server exited");
                }
                result = tftpd.serve() => {
                    result?;
                    bail!("TFTP server exited");
                }
                result = nvme::serve(nvme_listener, disks) => {
                    result?;
                    bail!("NVMe/TCP server exited");
                }
            }
        }
    }
}
