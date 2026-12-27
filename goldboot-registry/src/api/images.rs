//! Image endpoints: list, manifest, clusters, pull, screenshot, push, delete.

use super::{ApiError, blocking};
use crate::{
    pxe::targets::{Target, Targets},
    storage::Storage,
    vms::VmManager,
};
use anyhow::Result;
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Extension, Path, Request},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{Stream, StreamExt, TryStreamExt};
use goldboot::registry::protocol::{
    ClustersRequest, ImageListResponse, MANIFEST_CONTENT_TYPE, RegistryImageEntry,
};
use goldboot_image::ImageHandle;
use std::{path::PathBuf, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

/// `GET /v1/images`
pub async fn list(storage: Extension<Arc<Storage>>) -> Result<Json<ImageListResponse>, ApiError> {
    let storage = storage.0.clone();
    let images = blocking(move || {
        let mut images = Vec::new();
        for (name, tag) in storage.list()? {
            let path = storage.image_path(&name, &tag)?;
            match ImageHandle::open(&path) {
                Ok(h) => images.push((Target::new(&name, &tag, &h), h)),
                Err(e) => warn!(error = ?e, path = %path.display(), "skipping unreadable image"),
            }
        }
        let targets = Targets::new(images.iter().map(|(target, _)| target.clone()).collect());
        Ok(images
            .into_iter()
            .map(|(Target { name, tag, .. }, h)| RegistryImageEntry {
                netboot: targets.status(&name, &tag, h.primary_header.netboot_macs()),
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
            })
            .collect())
    })
    .await?;
    Ok(Json(ImageListResponse { images }))
}

/// The path of an image in the library, or why there's none.
pub(crate) fn existing_image(
    storage: &Storage,
    name: &str,
    tag: &str,
) -> Result<PathBuf, ApiError> {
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
        let handle = ImageHandle::open(existing_image(&storage, &name, &tag)?)?;
        Ok(handle.read_manifest_blob()?.to_bytes()?)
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
    Ok(octet_stream(len, ReaderStream::new(file)))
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

/// `POST /v1/images/:name/tags/:tag/clusters` — streams the requested byte
/// ranges of the cluster region. A POST because a disk that changed all over
/// needs more ranges than fit in a `Range` header.
pub async fn clusters(
    storage: Extension<Arc<Storage>>,
    Path((name, tag)): Path<(String, String)>,
    Json(ClustersRequest { ranges }): Json<ClustersRequest>,
) -> Result<Response, ApiError> {
    let storage = storage.0.clone();
    let (path, start, end) = blocking(move || {
        let path = existing_image(&storage, &name, &tag)?;
        let (start, end) = ImageHandle::open(&path)?.cluster_region_bounds()?;
        Ok((path, start, end))
    })
    .await?;

    let mut len = 0;
    let mut position = start;
    for range in &ranges {
        if range.start < position || range.end < range.start || range.end > end {
            return Err(ApiError::bad_request(format!(
                "{range:?} is out of order or not within the image's clusters ({start}..{end})"
            )));
        }
        len += range.end - range.start;
        position = range.end;
    }

    // The clones share a position, but each range is only opened once the one
    // before it was read
    let file = Arc::new(tokio::fs::File::open(&path).await?);
    let body = futures_util::stream::iter(ranges)
        .then(move |range| {
            let file = file.clone();
            async move {
                let mut file = file.try_clone().await?;
                file.seek(std::io::SeekFrom::Start(range.start)).await?;
                Ok::<_, std::io::Error>(ReaderStream::new(file.take(range.end - range.start)))
            }
        })
        .try_flatten();
    Ok(octet_stream(len, body))
}

/// A response streaming the `len` bytes of `body`.
fn octet_stream(
    len: u64,
    body: impl Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (header::CONTENT_LENGTH, HeaderValue::from(len)),
        ],
        Body::from_stream(body),
    )
        .into_response()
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
        Targets::warn_about(&storage, &name, &tag);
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
