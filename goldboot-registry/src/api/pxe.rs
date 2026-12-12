//! PXE endpoints: manage MAC→image mappings and serve assembled UKIs over
//! HTTP (for debugging and UEFI HTTP-boot firmware).

use super::{ApiError, blocking};
use crate::pxe::{PxeError, PxeState};
use axum::{
    Json, Router,
    extract::{Extension, Path},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use goldboot::registry::protocol::{PxeMappingEntry, PxeMappingListResponse, PxeMappingRequest};
use std::sync::Arc;
use tracing::info;

/// Routes merged into the main router when PXE is enabled.
pub fn router() -> Router {
    Router::new()
        .route("/v1/pxe", get(list))
        .route("/v1/pxe/{mac}", get(show).put(put).delete(delete))
        .route("/v1/pxe/{mac}/uki", get(uki))
}

fn parse_mac(mac: &str) -> Result<String, ApiError> {
    crate::pxe::mapping::normalize_mac(mac).map_err(|e| ApiError::bad_request(e.to_string()))
}

fn no_mapping(mac: &str) -> ApiError {
    ApiError::not_found(format!("no PXE mapping for {mac}"))
}

/// `GET /v1/pxe`
pub async fn list(state: Extension<Arc<PxeState>>) -> Json<PxeMappingListResponse> {
    Json(PxeMappingListResponse {
        mappings: state.mappings.list(),
    })
}

/// `GET /v1/pxe/:mac`
pub async fn show(
    state: Extension<Arc<PxeState>>,
    Path(mac): Path<String>,
) -> Result<Json<PxeMappingEntry>, ApiError> {
    let mac = parse_mac(&mac)?;
    state
        .mappings
        .get(&mac)
        .map(Json)
        .ok_or_else(|| no_mapping(&mac))
}

/// `PUT /v1/pxe/:mac`
pub async fn put(
    state: Extension<Arc<PxeState>>,
    Path(mac): Path<String>,
    Json(req): Json<PxeMappingRequest>,
) -> Result<StatusCode, ApiError> {
    let mac = parse_mac(&mac)?;
    let entry = PxeMappingEntry {
        mac: mac.clone(),
        name: req.name,
        tag: req.tag,
        cmdline: req.cmdline,
    };
    let created = state
        .mappings
        .put(entry)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    info!(event = "pxe.map", mac = %mac, "PXE mapping updated");
    Ok(if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    })
}

/// `DELETE /v1/pxe/:mac`
pub async fn delete(
    state: Extension<Arc<PxeState>>,
    Path(mac): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mac = parse_mac(&mac)?;
    if !state.mappings.remove(&mac)? {
        return Err(no_mapping(&mac));
    }
    info!(event = "pxe.unmap", mac = %mac, "PXE mapping removed");
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/pxe/:mac/uki` — the assembled UKI as an EFI binary.
pub async fn uki(
    state: Extension<Arc<PxeState>>,
    Path(mac): Path<String>,
) -> Result<Response, ApiError> {
    let mac = parse_mac(&mac)?;
    let state = state.0.clone();
    let uki = blocking(move || {
        state.uki_for_mac(&mac).map_err(|e| match e {
            PxeError::NoMapping(_) | PxeError::ImageNotFound(_) => {
                ApiError::not_found(e.to_string())
            }
            PxeError::Encrypted(_) | PxeError::NoNetboot(_) | PxeError::NoStub(_) => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
            }
            PxeError::Internal(e) => e.into(),
        })
    })
    .await?;

    Ok((
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/efi-image"),
        )],
        uki,
    )
        .into_response())
}
