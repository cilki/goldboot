//! Endpoints describing the OS types this registry can build. The types live
//! only in the registry, so `goldboot init` and `goldboot lsp` are thin
//! clients of these.

use super::ApiError;
use crate::builder::{
    os::{OsDescriptor, os_iter},
    prompt::ReplayPrompter,
};
use axum::{
    Json, Router,
    extract::Path,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use goldboot::registry::protocol::{OsConfigRequest, OsConfigResponse, OsEntry, OsListResponse};

/// The config schema generated from the OS and option types at build time.
const SCHEMA: &str = include_str!(concat!(env!("OUT_DIR"), "/rust_analyzer.json"));

pub fn router() -> Router {
    Router::new()
        .route("/v1/os", get(list))
        .route("/v1/os/{name}/config", post(config))
        .route("/v1/schema", get(schema))
}

/// `GET /v1/os`
pub async fn list() -> Json<OsListResponse> {
    let mut os: Vec<OsEntry> = os_iter()
        .map(|d| OsEntry {
            name: d.name.to_string(),
            architectures: d.architectures.to_vec(),
            alloy: (d.default)().os_alloy(),
        })
        .collect();
    os.sort_by(|a, b| a.name.cmp(&b.name));
    Json(OsListResponse { os })
}

/// Produce a configuration for the given OS type, prompting through the
/// answers in the request.
fn configure(
    descriptor: &OsDescriptor,
    request: OsConfigRequest,
) -> Result<OsConfigResponse, ApiError> {
    let mut os = (descriptor.default)();

    if request.prompt {
        let mut prompter = ReplayPrompter::new(request.answers);
        if let Err(e) = os.prompt(&mut prompter) {
            return match prompter.pending.take() {
                // The answers ran out, so ask for the next one
                Some(question) => Ok(OsConfigResponse::Question {
                    question,
                    notice: prompter.notice.take(),
                }),
                // An answer was rejected
                None => Err(ApiError::new(
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    format!("{e:#}"),
                )),
            };
        }
    }

    let ron_config = ron::ser::PrettyConfig::new()
        .struct_names(true)
        .enumerate_arrays(false)
        .compact_arrays(false);
    let ron = os
        .serialize_ron(&ron_config)
        .map_err(|e| ApiError::internal(format!("{e:#}")))?;
    Ok(OsConfigResponse::Config { ron })
}

/// `POST /v1/os/:name/config`
pub async fn config(
    Path(name): Path<String>,
    Json(request): Json<OsConfigRequest>,
) -> Result<Json<OsConfigResponse>, ApiError> {
    let descriptor = os_iter()
        .find(|d| d.name == name)
        .ok_or_else(|| ApiError::not_found(format!("unknown OS type '{name}'")))?;

    // Prompts are synchronous, and a builder with an unfinished one may panic
    tokio::task::spawn_blocking(move || configure(descriptor, request))
        .await
        .map_err(|_| ApiError::internal(format!("configuring {name} failed")))?
        .map(Json)
}

/// `GET /v1/schema`
pub async fn schema() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        SCHEMA,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldboot::registry::protocol::{PromptAnswer, PromptQuestion};

    fn descriptor(name: &str) -> &'static OsDescriptor {
        os_iter().find(|d| d.name == name).unwrap()
    }

    #[test]
    fn default_config_round_trips() {
        let response = configure(descriptor("AlpineLinux"), OsConfigRequest::default())
            .map_err(|e| e.1)
            .unwrap();
        let OsConfigResponse::Config { ron } = response else {
            panic!("expected a config");
        };
        assert!(ron.starts_with("AlpineLinux("));
        crate::builder::os::os_config_from_ron(&ron).unwrap();
    }

    #[test]
    fn prompting_asks_until_answers_suffice() {
        // The first question for Alpine is the minimum disk size
        let response = configure(
            descriptor("AlpineLinux"),
            OsConfigRequest {
                prompt: true,
                answers: vec![],
            },
        )
        .map_err(|e| e.1)
        .unwrap();
        let OsConfigResponse::Question { question, notice } = response else {
            panic!("expected a question");
        };
        assert!(matches!(question, PromptQuestion::Input { .. }));
        assert!(notice.is_none());

        // An invalid answer comes back as the same question with a notice
        let response = configure(
            descriptor("AlpineLinux"),
            OsConfigRequest {
                prompt: true,
                answers: vec![PromptAnswer::Text("bogus".into())],
            },
        )
        .map_err(|e| e.1)
        .unwrap();
        assert!(matches!(
            response,
            OsConfigResponse::Question {
                notice: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn schema_is_valid_json() {
        serde_json::from_str::<serde_json::Value>(SCHEMA).unwrap();
    }
}
