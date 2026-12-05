//! ISO library endpoints: list, inspect, upload, and delete install media
//! that builds reference as `registry:<name>:<tag>`.

use super::{ApiError, blocking};
use crate::isos::{IsoLibrary, PutError};
use axum::{
    Json, Router,
    extract::{Extension, Path, Query, Request},
    http::StatusCode,
    routing::get,
};
use futures_util::TryStreamExt;
use goldboot::registry::protocol::{IsoEntry, IsoListResponse, IsoRef};
use serde::Deserialize;
use std::sync::Arc;
use tracing::{info, warn};

pub fn router() -> Router {
    Router::new().route("/v1/isos", get(list)).route(
        "/v1/isos/{name}/tags/{tag}",
        get(show).put(push).delete(delete),
    )
}

fn iso_ref(name: &str, tag: &str) -> Result<IsoRef, ApiError> {
    IsoRef::new(name, tag).map_err(|e| ApiError::bad_request(format!("{e:#}")))
}

fn not_found(r: &IsoRef) -> ApiError {
    ApiError::not_found(format!("no ISO {r} in the registry"))
}

/// `GET /v1/isos`
pub async fn list(library: Extension<Arc<IsoLibrary>>) -> Result<Json<IsoListResponse>, ApiError> {
    let library = library.0.clone();
    let isos = blocking(move || {
        library.list().map_err(|e| {
            warn!(error = ?e, "ISO list failed");
            ApiError::internal(format!("{e:#}"))
        })
    })
    .await?;
    Ok(Json(IsoListResponse { isos }))
}

/// `GET /v1/isos/:name/tags/:tag` — hashes the ISO first if it was copied
/// into the library by hand.
pub async fn show(
    library: Extension<Arc<IsoLibrary>>,
    Path((name, tag)): Path<(String, String)>,
) -> Result<Json<IsoEntry>, ApiError> {
    let r = iso_ref(&name, &tag)?;
    let library = library.0.clone();
    let entry = blocking(move || {
        library
            .entry(&r, true)
            .map_err(|e| ApiError::internal(format!("{e:#}")))?
            .ok_or_else(|| not_found(&r))
    })
    .await?;
    Ok(Json(entry))
}

#[derive(Deserialize)]
pub struct PushParams {
    #[serde(default)]
    replace: bool,
}

/// `PUT /v1/isos/:name/tags/:tag` — the body is the ISO. An existing ISO
/// with the same name and tag is only replaced with `?replace=true`.
pub async fn push(
    library: Extension<Arc<IsoLibrary>>,
    Path((name, tag)): Path<(String, String)>,
    Query(params): Query<PushParams>,
    req: Request,
) -> Result<(StatusCode, Json<IsoEntry>), ApiError> {
    let r = iso_ref(&name, &tag)?;
    let body = tokio_util::io::StreamReader::new(
        req.into_body()
            .into_data_stream()
            .map_err(std::io::Error::other),
    );

    let library = library.0.clone();
    let entry = blocking(move || {
        let body = tokio_util::io::SyncIoBridge::new(body);
        library.put(&r, body, params.replace).map_err(|e| match e {
            PutError::Exists => ApiError::conflict(format!(
                "the registry already has an ISO {r}; replace it explicitly or choose another tag"
            )),
            PutError::Failed(e) => {
                warn!(error = ?e, iso = %r, "ISO upload failed");
                ApiError::bad_request(format!("upload failed: {e:#}"))
            }
        })
    })
    .await?;

    info!(
        event = "iso.push",
        iso = %format!("{}:{}", entry.name, entry.tag),
        bytes = entry.size
    );
    Ok((StatusCode::CREATED, Json(entry)))
}

/// `DELETE /v1/isos/:name/tags/:tag`
pub async fn delete(
    library: Extension<Arc<IsoLibrary>>,
    Path((name, tag)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let r = iso_ref(&name, &tag)?;
    let library = library.0.clone();
    blocking(move || match library.delete(&r) {
        Ok(true) => {
            info!(event = "iso.delete", iso = %r);
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(not_found(&r)),
        Err(e) => Err(ApiError::internal(format!("{e:#}"))),
    })
    .await
}
