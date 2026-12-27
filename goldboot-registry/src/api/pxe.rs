//! PXE endpoints: tell which image a machine netboots, and serve its UKI over
//! HTTP (for debugging and UEFI HTTP-boot firmware).

use super::{ApiError, blocking};
use crate::pxe::{PxeError, PxeState};
use axum::{
    Json, Router,
    extract::{ConnectInfo, Extension, Path},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use goldboot::registry::protocol::PxeResponse;
use goldboot_image::mac::MacAddress;
use std::{net::SocketAddr, sync::Arc};

/// Routes merged into the main router when PXE is enabled.
pub fn router() -> Router {
    Router::new()
        .route("/v1/pxe/{mac}", get(show))
        .route("/v1/pxe/{mac}/uki", get(uki))
}

fn parse_mac(mac: &str) -> Result<MacAddress, ApiError> {
    mac.parse()
        .map_err(|e: anyhow::Error| ApiError::bad_request(e.to_string()))
}

impl From<PxeError> for ApiError {
    fn from(e: PxeError) -> Self {
        match e {
            PxeError::NoImage(_) => ApiError::not_found(e.to_string()),
            PxeError::NoStub(_) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
            PxeError::Internal(e) => e.into(),
        }
    }
}

/// `GET /v1/pxe/:mac` — the image that the machine netboots.
pub async fn show(
    state: Extension<Arc<PxeState>>,
    Path(mac): Path<String>,
) -> Result<Json<PxeResponse>, ApiError> {
    let mac = parse_mac(&mac)?;
    let state = state.0.clone();
    let target = blocking(move || Ok(state.target(mac)?)).await?;
    Ok(Json(PxeResponse {
        mac: mac.to_string(),
        name: target.name,
        tag: target.tag,
    }))
}

/// `GET /v1/pxe/:mac/uki` — the assembled UKI as an EFI binary.
pub async fn uki(
    state: Extension<Arc<PxeState>>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    Path(mac): Path<String>,
) -> Result<Response, ApiError> {
    let mac = parse_mac(&mac)?;
    let state = state.0.clone();
    let uki = blocking(move || Ok(state.uki_for_mac(mac, client.ip())?)).await?;

    Ok((
        // UEFI HTTP boot goes by this type, because the URL doesn't end in
        // `.efi`: it doesn't boot what it can't tell is an EFI binary
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/efi"),
        )],
        uki,
    )
        .into_response())
}
