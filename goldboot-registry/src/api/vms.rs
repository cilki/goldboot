//! Test VM endpoints: boot an image from the library in a throwaway VM, and
//! see and drive its screen.

use super::ApiError;
use crate::{
    display,
    vms::{StartError, TestVm, VmManager},
};
use axum::{
    Json, Router,
    extract::{
        Extension, Path,
        ws::{Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    },
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use goldboot::registry::protocol::{
    DisplayInput, PowerRequest, StartTestVmRequest, TestVmListResponse, TestVmStatus,
};
use std::sync::{Arc, mpsc};
use tracing::{debug, info, warn};

pub fn router() -> Router {
    Router::new()
        .route("/v1/vms", get(list).post(create))
        .route("/v1/vms/{id}", get(show).delete(stop))
        .route("/v1/vms/{id}/screenshot", get(screenshot))
        .route("/v1/vms/{id}/power", post(power))
        .route("/v1/vms/{id}/display", get(display))
}

fn find(manager: &VmManager, id: &str) -> Result<Arc<TestVm>, ApiError> {
    manager
        .get(id)
        .ok_or_else(|| ApiError::not_found(format!("no VM with ID '{id}'")))
}

/// Run blocking work off the async executor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::internal("task failed"))?
}

/// `POST /v1/vms` — boot an image from the library.
pub async fn create(
    manager: Extension<Arc<VmManager>>,
    Json(request): Json<StartTestVmRequest>,
) -> Result<(StatusCode, Json<TestVmStatus>), ApiError> {
    let manager = manager.0.clone();
    let vm = blocking(move || {
        manager
            .start(&request.name, &request.tag)
            .map_err(|e| match e {
                StartError::NotFound(message) => ApiError::not_found(message),
                StartError::Invalid(message) => ApiError::bad_request(message),
                StartError::Internal(e) => ApiError::internal(format!("{e:#}")),
            })
    })
    .await?;

    info!(event = "vm.start", vm = %vm.id, image = %vm.name, tag = %vm.tag);
    Ok((StatusCode::CREATED, Json(vm.status())))
}

/// `GET /v1/vms`
pub async fn list(manager: Extension<Arc<VmManager>>) -> Json<TestVmListResponse> {
    Json(TestVmListResponse {
        vms: manager.list().iter().map(|vm| vm.status()).collect(),
    })
}

/// `GET /v1/vms/:id`
pub async fn show(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
) -> Result<Json<TestVmStatus>, ApiError> {
    Ok(Json(find(&manager, &id)?.status()))
}

/// `DELETE /v1/vms/:id` — stop the VM and discard its changes.
pub async fn stop(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let vm = find(&manager, &id)?;
    if !vm.state().is_active() {
        return Err(ApiError::conflict("the VM has already stopped"));
    }
    vm.stop();
    info!(event = "vm.stop", vm = %id);
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/vms/:id/screenshot` — a PNG of the VM's screen.
pub async fn screenshot(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let vm = find(&manager, &id)?;
    let png = blocking(move || {
        vm.screen()
            .map_err(|e| ApiError::conflict(format!("{e:#}")))?
            .to_png()
            .map_err(|e| ApiError::internal(format!("{e:#}")))
    })
    .await?;
    Ok((
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        png,
    )
        .into_response())
}

/// `POST /v1/vms/:id/power` — press the VM's reset or power button.
pub async fn power(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
    Json(request): Json<PowerRequest>,
) -> Result<StatusCode, ApiError> {
    let vm = find(&manager, &id)?;
    blocking(move || {
        vm.power(request.action)
            .map_err(|e| ApiError::conflict(format!("{e:#}")))
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/vms/:id/display` — a WebSocket carrying the VM's screen one way
/// and keyboard and pointer input the other (see [`display`]).
pub async fn display(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    let vm = find(&manager, &id)?
        .running()
        .ok_or_else(|| ApiError::conflict("the VM isn't running"))?;
    match upgrade {
        Ok(upgrade) => Ok(upgrade.on_upgrade(move |socket| serve_display(socket, vm.vnc_port))),
        Err(rejection) => Ok(rejection.into_response()),
    }
}

async fn serve_display(mut socket: WebSocket, vnc_port: u16) {
    let (input, input_rx) = mpsc::channel();
    let (output_tx, mut output) = tokio::sync::mpsc::channel(4);
    let bridge =
        tokio::task::spawn_blocking(move || display::bridge(vnc_port, input_rx, output_tx));

    loop {
        tokio::select! {
            message = output.recv() => match message {
                Some(message) => {
                    if socket.send(Message::Binary(message.into())).await.is_err() {
                        break;
                    }
                }
                // The bridge ended: the VM is gone
                None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<DisplayInput>(&text) {
                    Ok(event) => {
                        if input.send(event).is_err() {
                            break;
                        }
                    }
                    Err(e) => debug!("Ignoring display input: {e}"),
                },
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }

    // Disconnecting the input stops the bridge
    drop(input);
    drop(output);
    match bridge.await {
        Ok(Err(e)) => warn!("Display bridge failed: {e:#}"),
        Err(e) => warn!("Display bridge panicked: {e}"),
        Ok(Ok(())) => {}
    }
}
