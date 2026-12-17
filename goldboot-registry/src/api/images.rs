//! Image endpoints: list, manifest, clusters (range-supported), pull, push,
//! delete.

use super::{ApiError, blocking};
use crate::{storage::Storage, vms::VmManager};
use anyhow::Result;
use axum::{
    Json,
    body::Body,
    extract::{Extension, Path, Request},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use goldboot::registry::protocol::{ImageListResponse, MANIFEST_CONTENT_TYPE, RegistryImageEntry};
use goldboot_image::ImageHandle;
use std::{path::PathBuf, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

/// `GET /v1/images`
pub async fn list(storage: Extension<Arc<Storage>>) -> Result<Json<ImageListResponse>, ApiError> {
    let storage = storage.0.clone();
    let images = blocking(move || {
        let mut out = Vec::new();
        for (name, tag) in storage.list()? {
            let path = storage.image_path(&name, &tag)?;
            match ImageHandle::open(&path) {
                Ok(h) => out.push(RegistryImageEntry {
                    name,
                    tag,
                    size: h.primary_header.size,
                    file_size: h.file_size,
                    arch: h.primary_header.arch,
                    timestamp: h.primary_header.timestamp,
                    os: h.primary_header.elements.iter().map(|e| e.os()).collect(),
                    has_screenshot: h.primary_header.screenshot_region().is_some(),
                    // `h.id` is the content_id hex string (cluster-region SHA256).
                    id: h.id,
                }),
                Err(e) => warn!(error = ?e, path = %path.display(), "skipping unreadable image"),
            }
        }
        Ok(out)
    })
    .await?;
    Ok(Json(ImageListResponse { images }))
}

/// The path of an image in the library, or why there's none.
fn existing_image(storage: &Storage, name: &str, tag: &str) -> Result<PathBuf, ApiError> {
    let path = storage
        .image_path(name, tag)
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    if !path.exists() {
        return Err(ApiError::not_found(format!(
            "no image {name}:{tag} in the registry"
        )));
    }
    Ok(path)
}

/// `GET /v1/images/:name/tags/:tag/manifest`
pub async fn manifest(
    storage: Extension<Arc<Storage>>,
    Path((name, tag)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let storage = storage.0.clone();
    let blob_bytes = blocking(move || {
        let mut handle = ImageHandle::open(existing_image(&storage, &name, &tag)?)?;
        if handle.directory.is_none() {
            handle.load(None).map_err(|_| {
                anyhow::anyhow!("encrypted images are not yet supported by the registry")
            })?;
        }
        Ok(handle.read_manifest_blob()?.write_to())
    })
    .await?;

    Ok((
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static(MANIFEST_CONTENT_TYPE),
        )],
        blob_bytes,
    )
        .into_response())
}

/// `GET /v1/images/:name/tags/:tag` — the image file as it is stored, with
/// every section it has.
pub async fn pull(
    storage: Extension<Arc<Storage>>,
    Path((name, tag)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let file = tokio::fs::File::open(existing_image(&storage, &name, &tag)?).await?;
    let len = file.metadata().await?.len();
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (header::CONTENT_LENGTH, HeaderValue::from(len)),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

/// `GET /v1/images/:name/tags/:tag/screenshot` — a PNG of the build VM's
/// final screen.
pub async fn screenshot(
    storage: Extension<Arc<Storage>>,
    Path((name, tag)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let storage = storage.0.clone();
    let png = blocking(move || {
        ImageHandle::open(existing_image(&storage, &name, &tag)?)?
            .read_screenshot()?
            .ok_or_else(|| ApiError::not_found(format!("image {name}:{tag} has no screenshot")))
    })
    .await?;

    Ok((
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        png,
    )
        .into_response())
}

/// `GET /v1/images/:name/tags/:tag/clusters` — streams the cluster region.
/// Supports `Range:` for resume.
pub async fn clusters(
    storage: Extension<Arc<Storage>>,
    Path((name, tag)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let storage = storage.0.clone();
    let (file_path, cluster_start, cluster_end) = blocking(move || {
        let path = existing_image(&storage, &name, &tag)?;
        let mut handle = ImageHandle::open(&path)?;
        if handle.directory.is_none() {
            handle.load(None).ok();
        }
        let (start, end) = handle.cluster_region_bounds()?;
        Ok((path, start, end))
    })
    .await?;

    let total_len = cluster_end - cluster_start;
    let (range_start, range_end_inclusive) = parse_range_header(&headers, total_len)
        .map_err(|e| ApiError::new(StatusCode::RANGE_NOT_SATISFIABLE, format!("{e:#}")))?;

    let absolute_start = cluster_start + range_start;
    let absolute_len = range_end_inclusive - range_start + 1;

    let mut file = tokio::fs::File::open(&file_path).await?;
    file.seek(std::io::SeekFrom::Start(absolute_start)).await?;
    let limited = file.take(absolute_len);
    let stream = ReaderStream::new(limited);
    let body = Body::from_stream(stream.map_err(std::io::Error::from));

    let mut resp = Response::new(body);
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    resp.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&absolute_len.to_string()).unwrap(),
    );
    resp.headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if headers.contains_key(header::RANGE) {
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        resp.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!(
                "bytes {}-{}/{}",
                range_start, range_end_inclusive, total_len
            ))
            .unwrap(),
        );
    }
    Ok(resp)
}

/// Parse a single-range `Range: bytes=N-M` header against `total_len`.
/// Returns `(start, end_inclusive)` relative to the cluster region.
fn parse_range_header(headers: &HeaderMap, total_len: u64) -> Result<(u64, u64)> {
    let Some(value) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        if total_len == 0 {
            return Ok((0, 0));
        }
        return Ok((0, total_len - 1));
    };
    let body = value
        .strip_prefix("bytes=")
        .ok_or_else(|| anyhow::anyhow!("not a byte range"))?;
    let (s, e) = body
        .split_once('-')
        .ok_or_else(|| anyhow::anyhow!("malformed"))?;
    let start: u64 = s.parse()?;
    let end: u64 = if e.is_empty() {
        total_len - 1
    } else {
        e.parse()?
    };
    if start > end || end >= total_len {
        anyhow::bail!("out of bounds");
    }
    Ok((start, end))
}

/// `PUT /v1/images/:name/tags/:tag` — upload an image, streamed to disk.
/// Its size is capped by the RequestBodyLimitLayer on the router.
pub async fn push(
    storage: Extension<Arc<Storage>>,
    vms: Extension<Arc<VmManager>>,
    Path((name, tag)): Path<(String, String)>,
    req: Request,
) -> Result<StatusCode, ApiError> {
    let body = tokio_util::io::StreamReader::new(
        req.into_body()
            .into_data_stream()
            .map_err(std::io::Error::other),
    );

    let storage = storage.0.clone();
    blocking(move || {
        let body = tokio_util::io::SyncIoBridge::new(body);
        let written = storage.put(&name, &tag, body).map_err(|e| {
            warn!(error = ?e, "push failed");
            ApiError::bad_request(format!("upload failed: {e:#}"))
        })?;
        info!(
            event = "push.ok",
            image = %name,
            tag = %tag,
            bytes = written
        );
        Ok(())
    })
    .await?;

    prune_vm_disks(vms.0.clone());
    Ok(StatusCode::CREATED)
}

/// Drop the cached test VM disks of images that were deleted or replaced.
fn prune_vm_disks(vms: Arc<VmManager>) {
    tokio::task::spawn_blocking(move || vms.prune_disks());
}

/// `DELETE /v1/images/:name/tags/:tag`
pub async fn delete(
    storage: Extension<Arc<Storage>>,
    vms: Extension<Arc<VmManager>>,
    Path((name, tag)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    match storage.delete(&name, &tag) {
        Ok(true) => {
            info!(event = "delete.ok", image = %name, tag = %tag);
            prune_vm_disks(vms.0.clone());
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(ApiError::not_found(format!(
            "no image {name}:{tag} in the registry"
        ))),
        Err(e) => Err(ApiError::bad_request(format!("{e:#}"))),
    }
}
