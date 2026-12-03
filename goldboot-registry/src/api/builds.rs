//! Build endpoints: start a build from an uploaded context, then observe and
//! drive its VM.

use super::ApiError;
use crate::{
    builder::{
        qemu,
        session::{HoldRequest, VmHandle},
    },
    builds::{Build, BuildManager, BuildRequest, StartError},
};
use axum::{
    Json, Router,
    extract::{Extension, Path, Query, Request},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::TryStreamExt;
use goldboot::registry::protocol::{
    BuildListResponse, BuildLogResponse, BuildState, BuildStatus, CheckpointRequest,
    ContinueRequest, HistoryResponse, InputRequest, SCREEN_HASH_HEADER, SCREEN_HEIGHT_HEADER,
    SCREEN_WIDTH_HEADER, SerialResponse, TextResponse,
};
use serde::Deserialize;
use std::{
    sync::{Arc, mpsc},
    time::Duration,
};
use tracing::{info, warn};

pub fn router() -> Router {
    Router::new()
        .route("/v1/builds", get(list).post(create))
        .route("/v1/builds/{id}", get(show).delete(abort))
        .route("/v1/builds/{id}/logs", get(logs))
        .route("/v1/builds/{id}/screenshot", get(screenshot))
        .route("/v1/builds/{id}/text", get(text))
        .route("/v1/builds/{id}/serial", get(serial))
        .route("/v1/builds/{id}/input", post(input))
        .route("/v1/builds/{id}/checkpoint", post(checkpoint))
        .route("/v1/builds/{id}/restore", post(restore))
        .route("/v1/builds/{id}/history", get(history))
        .route("/v1/builds/{id}/continue", post(resume))
}

fn find(manager: &BuildManager, id: &str) -> Result<Arc<Build>, ApiError> {
    manager
        .get(id)
        .ok_or_else(|| ApiError::not_found(format!("no build with ID '{id}'")))
}

/// Run blocking work off the async executor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::internal("task failed"))?
}

#[derive(Deserialize)]
pub struct CreateParams {
    name: Option<String>,
    tag: Option<String>,
    #[serde(default)]
    hold: bool,
    #[serde(default)]
    clean: bool,
}

/// `POST /v1/builds` — the body is a tar archive of the context directory.
pub async fn create(
    manager: Extension<Arc<BuildManager>>,
    Query(params): Query<CreateParams>,
    req: Request,
) -> Result<(StatusCode, Json<BuildStatus>), ApiError> {
    let manager = manager.0.clone();
    let body = tokio_util::io::StreamReader::new(
        req.into_body()
            .into_data_stream()
            .map_err(std::io::Error::other),
    );

    let build = blocking(move || {
        let id = BuildManager::new_id();
        let context_dir = manager.context_dir(&id);

        // Unpacking refuses entries that would land outside the directory
        let unpacked = std::fs::create_dir_all(&context_dir).and_then(|_| {
            tar::Archive::new(tokio_util::io::SyncIoBridge::new(body)).unpack(&context_dir)
        });
        if let Err(e) = unpacked {
            let _ = std::fs::remove_dir_all(&context_dir);
            return Err(ApiError::bad_request(format!(
                "invalid build context archive: {e}"
            )));
        }

        manager
            .start(
                id,
                BuildRequest {
                    name: params.name,
                    tag: params.tag,
                    hold: params.hold,
                    clean: params.clean,
                },
            )
            .map_err(|e| match e {
                StartError::Invalid(message) => ApiError::bad_request(message),
                StartError::Conflict(message) => ApiError::conflict(message),
                StartError::Internal(e) => ApiError::internal(format!("{e:#}")),
            })
    })
    .await?;

    info!(event = "build.start", build = %build.id, image = %build.name, tag = %build.tag);
    Ok((StatusCode::CREATED, Json(build.status())))
}

/// `GET /v1/builds`
pub async fn list(manager: Extension<Arc<BuildManager>>) -> Json<BuildListResponse> {
    Json(BuildListResponse {
        builds: manager.list().iter().map(|b| b.status()).collect(),
    })
}

/// `GET /v1/builds/:id`
pub async fn show(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
) -> Result<Json<BuildStatus>, ApiError> {
    Ok(Json(find(&manager, &id)?.status()))
}

/// `DELETE /v1/builds/:id` — stop the build and its VM.
pub async fn abort(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let build = find(&manager, &id)?;
    if !build.session.state().is_active() {
        return Err(ApiError::conflict("the build has already finished"));
    }
    build.session.abort();
    info!(event = "build.abort", build = %id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct OffsetParams {
    #[serde(default)]
    offset: usize,
}

/// `GET /v1/builds/:id/logs`
pub async fn logs(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Query(params): Query<OffsetParams>,
) -> Result<Json<BuildLogResponse>, ApiError> {
    let (lines, next) = find(&manager, &id)?.session.logs(params.offset);
    Ok(Json(BuildLogResponse { lines, next }))
}

/// `GET /v1/builds/:id/serial`
pub async fn serial(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Query(params): Query<OffsetParams>,
) -> Result<Json<SerialResponse>, ApiError> {
    let (text, next) = find(&manager, &id)?.session.serial(params.offset);
    Ok(Json(SerialResponse { text, next }))
}

#[derive(Deserialize)]
pub struct ScreenshotParams {
    /// `top,left,width,height`
    rect: Option<String>,
}

fn parse_rect(rect: &str) -> Result<vnc::Rect, ApiError> {
    let parts: Vec<u16> = rect
        .split(',')
        .map(|p| p.trim().parse::<u16>())
        .collect::<Result<_, _>>()
        .map_err(|_| ApiError::bad_request(format!("invalid rectangle '{rect}'")))?;
    match parts.as_slice() {
        [top, left, width, height] => Ok(vnc::Rect {
            top: *top,
            left: *left,
            width: *width,
            height: *height,
        }),
        _ => Err(ApiError::bad_request(format!(
            "invalid rectangle '{rect}': expected top,left,width,height"
        ))),
    }
}

/// `GET /v1/builds/:id/screenshot` — a PNG of the VM's screen, or of the
/// last screen seen if the VM is gone.
pub async fn screenshot(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Query(params): Query<ScreenshotParams>,
) -> Result<Response, ApiError> {
    let build = find(&manager, &id)?;
    let rect = params.rect.as_deref().map(parse_rect).transpose()?;

    let (png, hash, width, height) = blocking(move || {
        let screen = build
            .screen()
            .map_err(|e| ApiError::conflict(format!("{e:#}")))?;
        let trimmed;
        let screen = match rect {
            Some(rect) => {
                trimmed = screen
                    .trim(rect)
                    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
                &trimmed
            }
            None => &*screen,
        };
        let png = screen
            .to_png()
            .map_err(|e| ApiError::internal(format!("{e:#}")))?;
        Ok((png, screen.hash(), screen.width, screen.height))
    })
    .await?;

    let mut response = (
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        png,
    )
        .into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&hash) {
        headers.insert(SCREEN_HASH_HEADER, value);
    }
    headers.insert(SCREEN_WIDTH_HEADER, HeaderValue::from(width));
    headers.insert(SCREEN_HEIGHT_HEADER, HeaderValue::from(height));
    Ok(response)
}

/// `GET /v1/builds/:id/text` — the text on the VM's screen, as OCR (and
/// therefore `wait_text_ocr!`) sees it.
pub async fn text(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
) -> Result<Json<TextResponse>, ApiError> {
    let build = find(&manager, &id)?;
    let text = blocking(move || {
        build
            .screen()
            .map_err(|e| ApiError::conflict(format!("{e:#}")))?
            .ocr_text()
            .map_err(|e| ApiError::internal(format!("{e:#}")))
    })
    .await?;
    Ok(Json(TextResponse { text }))
}

/// `POST /v1/builds/:id/input` — run interactive steps against a held
/// build's VM. Responds once they have all finished.
pub async fn input(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Json(request): Json<InputRequest>,
) -> Result<StatusCode, ApiError> {
    let build = find(&manager, &id)?;
    let (reply, result) = mpsc::channel();
    build
        .session
        .send(HoldRequest::Run {
            steps: request.steps,
            timeout: request.timeout.map(Duration::from_secs),
            reply,
        })
        .map_err(|e| ApiError::conflict(format!("{e:#}")))?;

    blocking(move || match result.recv() {
        Ok(Ok(())) => Ok(StatusCode::NO_CONTENT),
        Ok(Err(message)) => Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message)),
        // The build thread dropped the request without serving it
        Err(_) => Err(ApiError::conflict(
            "the build stopped being held before running the steps",
        )),
    })
    .await
}

/// The VM of a held build. Snapshots are only taken while held so they can't
/// race with the build script.
fn held_vm(build: &Build) -> Result<VmHandle, ApiError> {
    if build.session.state() != BuildState::Held {
        return Err(ApiError::conflict("build is not held"));
    }
    build
        .session
        .vm()
        .ok_or_else(|| ApiError::conflict("the build has no VM"))
}

/// `POST /v1/builds/:id/checkpoint` — snapshot the VM. Later builds of the
/// same image resume from the newest snapshot.
pub async fn checkpoint(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Json(request): Json<CheckpointRequest>,
) -> Result<StatusCode, ApiError> {
    let vm = held_vm(&*find(&manager, &id)?)?;
    blocking(move || {
        qemu::save_checkpoint(&vm.qmp_socket, &request.name).map_err(|e| {
            warn!(error = ?e, "checkpoint failed");
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}"))
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/builds/:id/restore` — roll the VM back to a snapshot.
pub async fn restore(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Json(request): Json<CheckpointRequest>,
) -> Result<StatusCode, ApiError> {
    let vm = held_vm(&*find(&manager, &id)?)?;
    blocking(move || {
        qemu::load_checkpoint(&vm.qmp_socket, &request.name).map_err(|e| {
            warn!(error = ?e, "restore failed");
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}"))
        })
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/builds/:id/history` — the interactive steps that have succeeded.
pub async fn history(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
) -> Result<Json<HistoryResponse>, ApiError> {
    Ok(Json(HistoryResponse {
        entries: find(&manager, &id)?.session.history(),
    }))
}

/// `POST /v1/builds/:id/continue` — resume a held build's script.
pub async fn resume(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Json(request): Json<ContinueRequest>,
) -> Result<StatusCode, ApiError> {
    find(&manager, &id)?
        .session
        .send(HoldRequest::Continue {
            retry: request.retry,
        })
        .map_err(|e| ApiError::conflict(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}
