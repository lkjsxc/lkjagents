//! The write surface runs on the private owner-only proxy route.
mod attachments;

use crate::{dto::Failure, guard::single_header};
use axum::{
    Json, RequestExt, Router,
    body::to_bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::post,
};
use crew_store::{
    commands,
    owner_posts::{self, Attachment, AttachmentFile},
};
use rand::Rng;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub owner: String,
    origin: String,
}

impl Config {
    pub(crate) fn validate(&self, web: &crate::dto::Config) -> Result<(), String> {
        if std::fs::canonicalize(&web.state_dir).ok().as_ref() != Some(&web.state_dir)
            || web
                .state_dir
                .to_str()
                .is_none_or(|path| path.chars().any(char::is_control))
        {
            return Err("owner_post requires a canonical absolute state_dir".into());
        }
        if crate::files::Files::exposes_attachments(web) {
            return Err("Files roots overlap owner attachment storage".into());
        }
        if !crate::dto::valid_name(&self.owner) {
            return Err("invalid owner_post owner".into());
        }
        let origin: Uri = self
            .origin
            .parse()
            .map_err(|_| "invalid owner_post origin")?;
        let host = origin
            .authority()
            .ok_or("missing owner_post host")?
            .as_str();
        if origin.scheme_str() != Some("https")
            || self.origin != format!("https://{host}")
            || host.contains('@')
            || web.allowed_hosts.as_slice() != [host]
            || web.allowed_origins.as_slice() != [self.origin.as_str()]
        {
            return Err("owner_post requires a single matching HTTPS Host and Origin".into());
        }
        Ok(())
    }
}

pub(crate) struct Gate {
    state: PathBuf,
    host: String,
    config: Config,
    token: String,
    writers: Arc<Semaphore>,
}

impl Gate {
    pub(crate) fn new(web: &crate::dto::Config, config: &Config) -> Self {
        Self {
            state: web.state_dir.clone(),
            host: web.allowed_hosts[0].clone(),
            config: config.clone(),
            token: format!("{:032x}", rand::rng().random::<u128>()),
            writers: Arc::new(Semaphore::new(8)),
        }
    }

    pub(crate) fn capabilities(&self) -> Value {
        json!({"owner_post":true,"page_token":self.token})
    }

    pub(crate) fn rejection(&self, headers: &HeaderMap) -> Option<StatusCode> {
        if !single_header(headers, "host").is_some_and(|host| host.eq_ignore_ascii_case(&self.host))
        {
            return Some(StatusCode::MISDIRECTED_REQUEST);
        }
        if single_header(headers, "origin") != Some(self.config.origin.as_str())
            || single_header(headers, "sec-fetch-site") != Some("same-origin")
            || single_header(headers, "x-crew-page-token") != Some(self.token.as_str())
        {
            return Some(StatusCode::FORBIDDEN);
        }
        if !matches!(
            media(headers).as_deref(),
            Some("application/json" | "multipart/form-data")
        ) {
            return Some(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        None
    }

    fn admit(&self, input: &Submission, files: &[AttachmentFile]) -> Result<Value, Failure> {
        owner_posts::submit(
            &self.state,
            &self.config.owner,
            &input.key,
            &input.text,
            files,
        )
        .map_err(|error| match error.reason.as_str() {
            "owner_post_input" => invalid(),
            "command_id_conflict" => conflict(),
            _ => unavailable(),
        })
    }

    fn receipt(mut result: Value, state: &std::path::Path) -> Result<Json<Value>, Failure> {
        if result["outcome"] == "admitted" {
            let request_id = result["request_id"]
                .as_str()
                .ok_or_else(unavailable)?
                .to_owned();
            let deadline = Instant::now() + Duration::from_secs(5);
            while result["outcome"] == "admitted" && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                result = commands::read(state, &request_id).map_err(|_| unavailable())?;
            }
        }
        if result["outcome"] == "owner_post_received"
            && result["id"]
                .as_u64()
                .is_some_and(|id| (1..(1 << 53)).contains(&id))
            && result["at"].as_str().is_some()
        {
            return Ok(Json(json!({"id":result["id"],"at":result["at"]})));
        }
        Err(unavailable())
    }
}

fn unavailable() -> Failure {
    Failure::new(503, "Post receipt unavailable")
}

fn invalid() -> Failure {
    Failure::new(400, "Invalid Post text or attachment data")
}

fn conflict() -> Failure {
    Failure::new(409, "This key already belongs to a different Post")
}

fn too_large() -> Failure {
    Failure::new(413, "Attachments must total 1 GiB or less.")
}

fn media(headers: &HeaderMap) -> Option<String> {
    let value = single_header(headers, "content-type")?;
    Some(value.split(';').next()?.trim().to_ascii_lowercase())
}

const JSON_LIMIT: usize = owner_posts::MAX_TEXT_BYTES * 6 + 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    key: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    key: String,
    text: String,
    attachments: Vec<Attachment>,
}

async fn submit(
    State(gate): State<Arc<Gate>>,
    request: Request,
) -> Result<impl IntoResponse, Failure> {
    let permit = gate
        .writers
        .clone()
        .try_acquire_owned()
        .map_err(|_| unavailable())?;
    let (input, files) = if media(request.headers()).as_deref() == Some("multipart/form-data") {
        let boundary = multer::parse_boundary(
            single_header(request.headers(), "content-type").ok_or_else(invalid)?,
        )
        .map_err(|_| invalid())?;
        if boundary.len() > 70 {
            return Err(invalid());
        }
        let stream = request.with_limited_body().into_body().into_data_stream();
        let (input, files) = tokio::time::timeout(
            Duration::from_secs(30 * 60),
            attachments::receive(&gate, stream, boundary),
        )
        .await
        .map_err(|_| unavailable())??;
        (input, Some(files))
    } else {
        let bytes = to_bytes(request.into_body(), JSON_LIMIT)
            .await
            .map_err(|error| {
                if std::error::Error::source(&error)
                    .is_some_and(|cause| cause.is::<http_body_util::LengthLimitError>())
                {
                    Failure::new(413, "Post text is too large")
                } else {
                    invalid()
                }
            })?;
        (serde_json::from_slice(&bytes).map_err(|_| invalid())?, None)
    };
    // Keep the writer permit through admission and a lost HTTP response.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = match files {
            Some(files) => files.admit(&gate, &input)?,
            None => gate.admit(&input, &[])?,
        };
        Gate::receipt(result, &gate.state)
    })
    .await
    .map_err(|_| unavailable())?
}

pub(crate) fn routes(gate: Arc<Gate>) -> Router {
    Router::new()
        .route("/api/posts", post(submit))
        .layer(DefaultBodyLimit::max(attachments::BODY_LIMIT))
        .with_state(gate)
}

#[cfg(test)]
mod tests;
