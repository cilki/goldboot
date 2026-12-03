//! PXE endpoints: manage MAC→image mappings and serve assembled UKIs over
//! HTTP (for debugging and UEFI HTTP-boot firmware).

use crate::pxe::{PxeError, PxeState};
use axum::{
    Json, Router,
    extract::{Extension, Path},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use goldboot::registry::protocol::{
    ErrorResponse, PxeMappingEntry, PxeMappingListResponse, PxeMappingRequest,
};
use std::sync::Arc;
use tracing::{info, warn};

/// Routes merged into the main router when PXE is enabled.
pub fn router() -> Router {
    Router::new()
        .route("/v1/pxe", get(list))
        .route("/v1/pxe/{mac}", get(show).put(put).delete(delete))
        .route("/v1/pxe/{mac}/uki", get(uki))
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorResponse {
            message: message.into(),
        }),
    )
        .into_response()
}

fn parse_mac(mac: &str) -> Result<String, Response> {
    crate::pxe::mapping::normalize_mac(mac)
        .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))
}

/// `GET /v1/pxe`
pub async fn list(state: Extension<Arc<PxeState>>) -> Json<PxeMappingListResponse> {
    Json(PxeMappingListResponse {
        mappings: state.mappings.list(),
    })
}

/// `GET /v1/pxe/:mac`
pub async fn show(state: Extension<Arc<PxeState>>, Path(mac): Path<String>) -> Response {
    let mac = match parse_mac(&mac) {
        Ok(mac) => mac,
        Err(resp) => return resp,
    };
    match state.mappings.get(&mac) {
        Some(entry) => Json(entry).into_response(),
        None => error(StatusCode::NOT_FOUND, format!("no PXE mapping for {mac}")),
    }
}

/// `PUT /v1/pxe/:mac`
pub async fn put(
    state: Extension<Arc<PxeState>>,
    Path(mac): Path<String>,
    Json(req): Json<PxeMappingRequest>,
) -> Response {
    let mac = match parse_mac(&mac) {
        Ok(mac) => mac,
        Err(resp) => return resp,
    };
    let entry = PxeMappingEntry {
        mac: mac.clone(),
        name: req.name,
        tag: req.tag,
        cmdline: req.cmdline,
    };
    match state.mappings.put(entry) {
        Ok(created) => {
            info!(event = "pxe.map", mac = %mac, "PXE mapping updated");
            if created {
                StatusCode::CREATED.into_response()
            } else {
                StatusCode::OK.into_response()
            }
        }
        Err(e) => error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

/// `DELETE /v1/pxe/:mac`
pub async fn delete(state: Extension<Arc<PxeState>>, Path(mac): Path<String>) -> Response {
    let mac = match parse_mac(&mac) {
        Ok(mac) => mac,
        Err(resp) => return resp,
    };
    match state.mappings.remove(&mac) {
        Ok(true) => {
            info!(event = "pxe.unmap", mac = %mac, "PXE mapping removed");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, format!("no PXE mapping for {mac}")),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `GET /v1/pxe/:mac/uki` — the assembled UKI as an EFI binary.
pub async fn uki(state: Extension<Arc<PxeState>>, Path(mac): Path<String>) -> Response {
    let mac = match parse_mac(&mac) {
        Ok(mac) => mac,
        Err(resp) => return resp,
    };

    let state = state.0.clone();
    let result = match tokio::task::spawn_blocking(move || state.uki_for_mac(&mac)).await {
        Ok(result) => result,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "task failed"),
    };

    match result {
        Ok(bytes) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/efi-image"),
            )],
            bytes.to_vec(),
        )
            .into_response(),
        Err(e @ (PxeError::NoMapping(_) | PxeError::ImageNotFound(_))) => {
            error(StatusCode::NOT_FOUND, e.to_string())
        }
        Err(
            e @ (PxeError::Encrypted(_) | PxeError::NoNetboot(_) | PxeError::NoStub(_)),
        ) => error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        Err(PxeError::Internal(e)) => {
            warn!(error = ?e, "UKI assembly failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
        }
    }
}
