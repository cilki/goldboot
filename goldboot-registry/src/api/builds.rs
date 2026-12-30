//! Build endpoints: start a build from an uploaded context, then observe and
//! drive its VM.

use super::{ApiError, Upload, blocking};
use crate::{
    builder::{qemu, session::HoldRequest},
    builds::{Build, BuildManager, BuildRequest},
};
use axum::{
    Json, Router,
    extract::{Extension, Path, Query},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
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
        // Later builds of the same image resume from the newest checkpoint
        .route(
            "/v1/builds/{id}/checkpoint",
            post(|manager, id, request| snapshot(manager, id, request, qemu::save_checkpoint)),
        )
        .route(
            "/v1/builds/{id}/restore",
            post(|manager, id, request| snapshot(manager, id, request, qemu::load_checkpoint)),
        )
        .route("/v1/builds/{id}/history", get(history))
        .route("/v1/builds/{id}/continue", post(resume))
}

fn find(manager: &BuildManager, id: &str) -> Result<Arc<Build>, ApiError> {
    manager
        .get(id)
        .ok_or_else(|| ApiError::not_found(format!("no build with ID '{id}'")))
}

#[derive(Deserialize)]
pub struct CreateParams {
    name: Option<String>,
    tag: Option<String>,
    #[serde(default)]
    hold: bool,
    #[serde(default)]
    clean: bool,
    config: Option<String>,
}

/// `POST /v1/builds` — the body is a tar archive of the context directory.
/// Starts a build of each image its config defines, or only of the one called
/// `name`. The config is `goldboot.ron` at the top of the archive, or else
/// the file at the path `config`.
pub async fn create(
    Extension(manager): Extension<Arc<BuildManager>>,
    Query(params): Query<CreateParams>,
    Upload(body): Upload,
) -> Result<(StatusCode, Json<BuildListResponse>), ApiError> {
    let builds = blocking(move || {
        let id = BuildManager::new_id();
        let context_dir = manager.context_dir(&id);

        // Unpacking refuses entries that would land outside the directory
        let unpacked = std::fs::create_dir_all(&context_dir)
            .and_then(|_| tar::Archive::new(body).unpack(&context_dir));
        if let Err(e) = unpacked {
            let _ = std::fs::remove_dir_all(&context_dir);
            return Err(ApiError::bad_request(format!(
                "invalid build context archive: {e}"
            )));
        }

        manager.start(
            id,
            BuildRequest {
                name: params.name,
                tag: params.tag,
                hold: params.hold,
                clean: params.clean,
                config: params.config,
            },
        )
    })
    .await?;

    for build in &builds {
        info!(event = "build.start", build = %build.id, image = %build.name, tag = %build.tag);
    }
    Ok((
        StatusCode::CREATED,
        Json(BuildListResponse {
            builds: builds.iter().map(|b| b.status()).collect(),
        }),
    ))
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
        let screen = build.screen().map_err(ApiError::conflict)?;
        let trimmed;
        let screen = match rect {
            Some(rect) => {
                trimmed = screen.trim(rect).map_err(ApiError::bad_request)?;
                &trimmed
            }
            None => &*screen,
        };
        Ok((screen.to_png()?, screen.hash(), screen.width, screen.height))
    })
    .await?;

    Ok((
        [(header::CONTENT_TYPE, "image/png")],
        [(SCREEN_HASH_HEADER, hash)],
        [(SCREEN_WIDTH_HEADER, width), (SCREEN_HEIGHT_HEADER, height)],
        png,
    )
        .into_response())
}

/// `GET /v1/builds/:id/text` — the text on the VM's screen, as OCR (and
/// therefore `wait_text_ocr!`) sees it.
pub async fn text(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
) -> Result<Json<TextResponse>, ApiError> {
    let build = find(&manager, &id)?;
    let text = blocking(move || {
        let screen = build.screen().map_err(ApiError::conflict)?;
        Ok(screen.ocr_text()?)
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
        .map_err(ApiError::conflict)?;

    blocking(move || match result.recv() {
        Ok(Ok(())) => Ok(StatusCode::NO_CONTENT),
        Ok(Err(message)) => Err(ApiError::unprocessable(message)),
        // The build thread dropped the request without serving it
        Err(_) => Err(ApiError::conflict(
            "the build stopped being held before running the steps",
        )),
    })
    .await
}

/// `POST /v1/builds/:id/checkpoint` and `POST /v1/builds/:id/restore` —
/// snapshot the VM of a held build, or roll it back to a snapshot. Only while
/// it's held, so this can't race with the build script.
async fn snapshot(
    manager: Extension<Arc<BuildManager>>,
    Path(id): Path<String>,
    Json(request): Json<CheckpointRequest>,
    action: fn(&std::path::Path, &str) -> anyhow::Result<()>,
) -> Result<StatusCode, ApiError> {
    let build = find(&manager, &id)?;
    if build.session.state() != BuildState::Held {
        return Err(ApiError::conflict("build is not held"));
    }
    let vm = build
        .session
        .vm()
        .ok_or_else(|| ApiError::conflict("the build has no VM"))?;
    blocking(move || {
        action(&vm.qmp_socket, &request.name).map_err(|e| {
            warn!(error = ?e, "checkpoint or restore failed");
            ApiError::unprocessable(e)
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
        .map_err(ApiError::conflict)?;
    Ok(StatusCode::NO_CONTENT)
}
