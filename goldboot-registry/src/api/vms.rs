//! Test VM endpoints: boot an image from the library in a throwaway VM, and
//! see and drive its screen.

use super::{ApiError, blocking};
use crate::{
    display,
    vms::{TestVm, VmManager},
};
use axum::{
    Json, Router,
    extract::{
        Extension, Path,
        ws::{Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use goldboot::registry::protocol::{
    DisplayInput, PowerRequest, StartTestVmRequest, TestVmListResponse, TestVmStatus,
};
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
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

/// `POST /v1/vms` — boot an image from the library.
pub async fn create(
    Extension(manager): Extension<Arc<VmManager>>,
    Json(request): Json<StartTestVmRequest>,
) -> Result<(StatusCode, Json<TestVmStatus>), ApiError> {
    let vm = blocking(move || manager.start(&request.name, &request.tag)).await?;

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
        let screen = vm.screen().map_err(ApiError::conflict)?;
        Ok(screen.to_png()?)
    })
    .await?;
    Ok(([(header::CONTENT_TYPE, "image/png")], png).into_response())
}

/// `POST /v1/vms/:id/power` — press the VM's reset or power button.
pub async fn power(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
    Json(request): Json<PowerRequest>,
) -> Result<StatusCode, ApiError> {
    let vm = find(&manager, &id)?;
    blocking(move || vm.power(request.action).map_err(ApiError::conflict)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/vms/:id/display` — a WebSocket carrying the VM's screen one way
/// and keyboard and pointer input the other (see [`display`]). The VM stops
/// once its last client disconnects.
pub async fn display(
    manager: Extension<Arc<VmManager>>,
    Path(id): Path<String>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    let vm = find(&manager, &id)?;
    let vnc_port = vm
        .running()
        .ok_or_else(|| ApiError::conflict("the VM isn't running"))?
        .vnc_port;
    match upgrade {
        Ok(upgrade) => Ok(upgrade.on_upgrade(move |socket| async move {
            // Only a client that got this far counts: one that gave up on
            // the handshake would otherwise stop the VM
            let _viewer = vm.attach();
            serve_display(socket, vnc_port).await
        })),
        Err(rejection) => Ok(rejection.into_response()),
    }
}

/// How often a display client is pinged
const PING_INTERVAL: Duration = Duration::from_secs(5);

/// How long a display client can stay silent, or take to accept a message,
/// before it's taken to be gone. Clients answer pings, so only one that
/// vanished without closing the connection is.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Send a message to a display client. Returns whether it got through.
async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        tokio::time::timeout(CLIENT_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

async fn serve_display(mut socket: WebSocket, vnc_port: u16) {
    let (input, input_rx) = mpsc::channel();
    let (output_tx, mut output) = tokio::sync::mpsc::channel(4);
    let bridge =
        tokio::task::spawn_blocking(move || display::bridge(vnc_port, input_rx, output_tx));

    let mut ping = tokio::time::interval(PING_INTERVAL);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            message = output.recv() => match message {
                Some(message) => {
                    if !send(&mut socket, Message::Binary(message.into())).await {
                        break;
                    }
                }
                // The bridge ended: the VM is gone
                None => {
                    send(&mut socket, Message::Close(None)).await;
                    break;
                }
            },
            message = socket.recv() => {
                let Some(Ok(message)) = message else { break };
                heard = Instant::now();
                match message {
                    Message::Text(text) => match serde_json::from_str::<DisplayInput>(&text) {
                        Ok(event) => {
                            if input.send(event).is_err() {
                                break;
                            }
                        }
                        Err(e) => debug!("Ignoring display input: {e}"),
                    },
                    Message::Close(_) => break,
                    _ => {}
                }
            },
            _ = ping.tick() => {
                if heard.elapsed() >= CLIENT_TIMEOUT {
                    info!("Display client stopped answering");
                    break;
                }
                if !send(&mut socket, Message::Ping(Default::default())).await {
                    break;
                }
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
