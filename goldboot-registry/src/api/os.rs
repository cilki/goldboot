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
    goldboot_image::validate_ref_segment(&request.name)
        .map_err(|e| ApiError::bad_request(format!("invalid image name: {e}")))?;

    let mut os = (descriptor.default)();
    os.os_set_image_name(request.name);
    if let Some(arch) = request.arch {
        if !descriptor.architectures.contains(&arch) {
            return Err(ApiError::bad_request(format!(
                "{} doesn't support {arch}",
                descriptor.name
            )));
        }
        os.os_set_arch(arch);
    }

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
    let ron = reveal_secrets(&os.serialize_ron(&ron_config)?, &os.os_secrets())?;
    Ok(OsConfigResponse::Config { ron })
}

/// What a `roniker::Secret` serializes as, whatever its value.
const REDACTED_SECRET: &str = r#"Encrypted("<redacted>")"#;

/// Write the secrets of a serialized config back in plaintext, in the order
/// they appear, so the config `goldboot init` writes holds the passwords that
/// were answered (or defaulted) rather than placeholders.
fn reveal_secrets(ron: &str, secrets: &[&str]) -> anyhow::Result<String> {
    let mut pieces = ron.split(REDACTED_SECRET);
    if pieces.clone().count() != secrets.len() + 1 {
        anyhow::bail!(
            "the configuration holds {} secrets, but {} values were found for them",
            pieces.count() - 1,
            secrets.len()
        );
    }

    let mut revealed = pieces.next().unwrap_or_default().to_string();
    for (secret, piece) in secrets.iter().zip(pieces) {
        revealed.push_str(&format!("Plaintext({})", ron::to_string(secret)?));
        revealed.push_str(piece);
    }
    Ok(revealed)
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
    use goldboot_image::ImageArch;
    use strum::IntoEnumIterator;

    fn descriptor(name: &str) -> &'static OsDescriptor {
        os_iter().find(|d| d.name == name).unwrap()
    }

    /// A request to configure an element of the image `image`.
    fn request(prompt: bool, answers: Vec<PromptAnswer>) -> OsConfigRequest {
        OsConfigRequest {
            name: "image".into(),
            arch: None,
            prompt,
            answers,
        }
    }

    #[test]
    fn default_config_round_trips() {
        let response = configure(descriptor("AlpineLinux"), request(false, vec![]))
            .map_err(|e| e.1)
            .unwrap();
        let OsConfigResponse::Config { ron } = response else {
            panic!("expected a config");
        };
        assert!(ron.starts_with("AlpineLinux("));
        assert!(ron.contains(r#"name: "image""#), "{ron}");
        assert!(ron.contains(r#"password: Plaintext("root")"#), "{ron}");
        let config = crate::builder::os::os_config_from_ron(&ron).unwrap();
        assert_eq!(config.0.os_image_name(), "image");
        config.0.os_validate().unwrap();
    }

    #[test]
    fn configs_need_an_image_name() {
        for name in ["", "a/b"] {
            let request = OsConfigRequest {
                name: name.into(),
                ..Default::default()
            };
            let ApiError(status, _) = configure(descriptor("AlpineLinux"), request).unwrap_err();
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{name:?}");
        }
    }

    #[test]
    fn configs_are_for_the_requested_architecture() {
        for os in os_iter() {
            for arch in ImageArch::iter() {
                let request = OsConfigRequest {
                    arch: Some(arch),
                    ..request(false, vec![])
                };
                let response = configure(os, request);
                if !os.architectures.contains(&arch) {
                    assert!(response.is_err(), "{} {arch}", os.name);
                    continue;
                }
                let Ok(OsConfigResponse::Config { ron }) = response else {
                    panic!("expected a config");
                };
                let config = crate::builder::os::os_config_from_ron(&ron).unwrap();
                assert_eq!(config.0.os_arch(), arch, "{}", os.name);
            }
        }
    }

    /// Answer every question: the passwords in turn, one extra user for each
    /// name that's given, and the default for everything else. Like the
    /// client, this only gives the last answer again when it's rejected.
    fn prompted_config(name: &str, usernames: &[&str], passwords: &[&str]) -> String {
        let mut answers = Vec::new();
        let mut passwords = passwords.iter();
        let mut usernames = usernames.iter().peekable();
        loop {
            let question = match configure(descriptor(name), request(true, answers.clone()))
                .map_err(|e| e.1)
                .unwrap()
            {
                OsConfigResponse::Config { ron } => return ron,
                OsConfigResponse::Question { question, .. } => question,
            };
            answers.push(match question {
                PromptQuestion::Password { .. } => {
                    PromptAnswer::Text(passwords.next().expect("too few passwords").to_string())
                }
                PromptQuestion::Confirm { prompt, .. } if prompt == "Add a user account?" => {
                    PromptAnswer::Bool(usernames.peek().is_some())
                }
                PromptQuestion::Confirm { prompt, .. } if prompt.ends_with("an administrator?") => {
                    PromptAnswer::Bool(true)
                }
                PromptQuestion::Confirm { default, .. } => PromptAnswer::Bool(default),
                PromptQuestion::Input { prompt, .. } if prompt == "Username" => {
                    PromptAnswer::Text(usernames.next().expect("too few usernames").to_string())
                }
                PromptQuestion::Input { default, .. } => {
                    PromptAnswer::Text(default.unwrap_or_default())
                }
                PromptQuestion::Select { default, .. } => PromptAnswer::Index(default),
            });
        }
    }

    #[test]
    fn accepting_every_default_gives_the_default_config() {
        for os in os_iter() {
            let ron = prompted_config(os.name, &[], &["root"]);
            let Ok(OsConfigResponse::Config { ron: default }) =
                configure(os, request(false, vec![]))
            else {
                panic!("expected a config");
            };
            assert_eq!(ron, default, "{}", os.name);
            let config = crate::builder::os::os_config_from_ron(&ron).unwrap();
            config.0.os_validate().unwrap();
        }
    }

    #[test]
    fn unusable_usernames_are_asked_for_again() {
        // The last of these is the only one that can be used
        let ron = prompted_config("Debian", &["bob smith", "root", "bob"], &["toor", "pw"]);
        assert!(ron.contains(r#"username: "bob""#), "{ron}");
        assert!(!ron.contains("bob smith"), "{ron}");

        let ron = prompted_config("Windows11", &["Guest", "bob smith"], &["pw"]);
        assert!(ron.contains(r#"username: "bob smith""#), "{ron}");
        assert!(!ron.contains("Guest"), "{ron}");
    }

    #[test]
    fn added_windows_users_replace_the_default_one() {
        // Which has the same name
        let ron = prompted_config("Windows11", &["admin"], &["hunter2"]);
        assert_eq!(ron.matches("username:").count(), 1, "{ron}");
        assert!(ron.contains(r#"password: "hunter2""#), "{ron}");
    }

    #[test]
    fn prompted_passwords_are_written_in_plaintext() {
        let ron = prompted_config("AlpineLinux", &["alice"], &[r#"r"o)o]t"#, "it's"]);
        assert!(!ron.contains("<redacted>"), "{ron}");
        let config = crate::builder::os::os_config_from_ron(&ron).unwrap();
        config.0.os_validate().unwrap();
        assert_eq!(config.0.os_secrets(), [r#"r"o)o]t"#, "it's"]);
    }

    #[test]
    fn secrets_must_match_their_placeholders() {
        assert_eq!(
            reveal_secrets(
                r#"(a: Encrypted("<redacted>"), b: Encrypted("<redacted>"))"#,
                &["x", "\"y"]
            )
            .unwrap(),
            r#"(a: Plaintext("x"), b: Plaintext("\"y"))"#
        );
        assert!(reveal_secrets(r#"(a: Encrypted("<redacted>"))"#, &[]).is_err());
        assert!(reveal_secrets("()", &["x"]).is_err());
    }

    #[test]
    fn prompting_asks_until_answers_suffice() {
        // The first question for Alpine is the minimum disk size
        let response = configure(descriptor("AlpineLinux"), request(true, vec![]))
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
            request(true, vec![PromptAnswer::Text("bogus".into())]),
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
    fn schema_describes_every_type_configs_use() {
        // `goldboot lsp` reports an error wherever a config uses a type that
        // the schema doesn't have
        let schema: roniker::RustAnalyzer = serde_json::from_str(SCHEMA).unwrap();

        // The modules of the types configs are made of, which leaves out the
        // OS definitions that aren't registered
        let mut modules = vec!["crate::builder::options", "crate::builder::steps"];
        for os in os_iter() {
            let config = schema.get_written_type(os.name).expect(os.name);
            modules.push(config.name.rsplit_once("::").unwrap().0);
        }
        let mut unknown = schema.validate_field_types();
        unknown.retain(|(owner, ..)| modules.iter().any(|module| owner.starts_with(module)));
        assert_eq!(unknown, []);
    }
}
