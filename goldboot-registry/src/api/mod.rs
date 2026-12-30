pub mod builds;
pub mod images;
pub mod isos;
pub mod os;
pub mod pxe;
pub mod vms;

use axum::{
    Json,
    extract::{FromRequest, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use goldboot::registry::protocol::ErrorResponse;
use std::{convert::Infallible, fmt::Display, pin::Pin};
use tokio::io::AsyncRead;
use tokio_util::io::{StreamReader, SyncIoBridge};
use tracing::warn;

/// An error status with a message the client can show.
#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub String);

/// The messages can be errors, which are shown with their causes.
impl ApiError {
    fn new(status: StatusCode, message: impl Display) -> Self {
        Self(status, format!("{message:#}"))
    }

    pub fn not_found(message: impl Display) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Display) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub fn bad_request(message: impl Display) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn unprocessable(message: impl Display) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    pub fn internal(message: impl Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

/// A failure that isn't the client's doing, so `?` turns it into a 500.
impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        let e = e.into();
        warn!(error = ?e, "request failed");
        Self::internal(e)
    }
}

/// Run blocking work off the async executor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::internal("task failed"))?
}

/// The body of a request, for blocking code to read as it arrives.
pub struct Upload(SyncIoBridge<Pin<Box<dyn AsyncRead + Send>>>);

impl<S: Sync> FromRequest<S> for Upload {
    type Rejection = Infallible;

    async fn from_request(request: Request, _: &S) -> Result<Self, Infallible> {
        let body = request.into_body().into_data_stream();
        let body = StreamReader::new(body.map_err(std::io::Error::other));
        Ok(Self(SyncIoBridge::new(Box::pin(body))))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorResponse { message: self.1 })).into_response()
    }
}
