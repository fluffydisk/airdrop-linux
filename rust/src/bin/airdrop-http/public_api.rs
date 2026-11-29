use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::{Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use super::{DownloadRequest, Server, problem};
use airdrop_workspace::{gateway::Gateway, validate_name};

pub async fn serve(state: Arc<Server>, proxy: &Gateway, request: Request) -> Response {
    if !super::origin_allowed(request.headers()) {
        return problem(StatusCode::FORBIDDEN, "Origin not allowed");
    }
    let path = request
        .uri()
        .path()
        .get(5..)
        .and_then(|path| path.strip_prefix('/'))
        .unwrap_or_default();
    let path = path.strip_suffix('/').unwrap_or(path);
    let (route, file) = path.split_once('/').unwrap_or((path, ""));
    match (request.method(), route.to_ascii_lowercase().as_str(), file) {
        (&Method::GET | &Method::HEAD, "version", "") => {
            let manifest: Value = serde_json::from_str(include_str!("../../../../package.json"))
                .expect("valid bundled package metadata");
            Json(json!({ "version": manifest["version"] })).into_response()
        }
        (&Method::GET | &Method::HEAD, "health", "") => super::health_response(state).await,
        (&Method::GET | &Method::HEAD, "vapid-public-key", "") => {
            super::public_key_response(&state)
        }
        (&Method::POST, "subscribe", "") => subscribe(state, request).await,
        (&Method::PUT, "files", file) if !file.is_empty() && !file.contains('/') => {
            if file.match_indices('%').any(|(index, _)| {
                file.as_bytes()
                    .get(index + 1..index + 3)
                    .is_none_or(|digits| !digits.iter().all(u8::is_ascii_hexdigit))
            }) {
                return problem(StatusCode::BAD_REQUEST, "Invalid file name");
            }
            let Ok(name) = percent_decode_str(file).decode_utf8() else {
                return problem(StatusCode::BAD_REQUEST, "Invalid file name");
            };
            if validate_name(&name).is_err() {
                return problem(StatusCode::BAD_REQUEST, "Invalid file name");
            }
            let name = name.into_owned();
            if !super::workspace_is_current(&state).await {
                return problem(StatusCode::SERVICE_UNAVAILABLE, "File workspace differs");
            }
            super::upload_file(state, name, String::new(), false, request.into_body()).await
        }
        (&Method::POST, "archive", "") => archive(state, request).await,
        _ => proxy.forward(request, true).await.unwrap_or_else(|_| {
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "Local workspace API is temporarily unavailable",
            )
        }),
    }
}

async fn subscribe(state: Arc<Server>, request: Request) -> Response {
    if media_type(&request) != Some("application/json") {
        return problem(StatusCode::BAD_REQUEST, "Invalid push subscription");
    }
    let content = match read_body(request, 16 * 1024).await {
        Ok(content) => content,
        Err(response) => return response,
    };
    let Ok(subscription) = json_body::<Value>(&content) else {
        return problem(StatusCode::BAD_REQUEST, "Invalid push subscription");
    };
    if !super::workspace_is_current(&state).await {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "File workspace differs");
    }
    super::store_subscription(state, subscription).await
}

async fn archive(state: Arc<Server>, request: Request) -> Response {
    let invalid = || {
        problem(
            StatusCode::BAD_REQUEST,
            "Select 1–1000 unique, shareable files",
        )
    };
    let form = match media_type(&request) {
        Some("application/json") => false,
        Some("application/x-www-form-urlencoded") => true,
        _ => return invalid(),
    };
    let content = match read_body(request, 64 * 1024).await {
        Ok(content) => content,
        Err(response) => return response,
    };
    let (names, validate_only) = if form {
        let parameters = url::form_urlencoded::parse(&content);
        let mut files = parameters.filter_map(|(key, value)| (key == "files").then_some(value));
        let Some(files_json) = files.next() else {
            return invalid();
        };
        if files.next().is_some() {
            return invalid();
        }
        (serde_json::from_str::<Vec<String>>(&files_json), false)
    } else {
        let Ok(value) = json_body::<Value>(&content) else {
            return invalid();
        };
        let validate = value["validateOnly"].as_bool().unwrap_or(false);
        (serde_json::from_value(value["files"].clone()), validate)
    };
    let Ok(names) = names else {
        return invalid();
    };
    let mut seen = std::collections::HashSet::new();
    if names.is_empty()
        || names.len() > 1000
        || !names
            .iter()
            .all(|name| validate_name(name).is_ok() && seen.insert(name))
    {
        return invalid();
    }
    if !super::workspace_is_current(&state).await {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "File workspace differs");
    }
    let lease = match super::acquire_http_lease(&state).await {
        Ok(lease) => lease,
        Err(response) => return response,
    };
    let archive_name = chrono::Local::now()
        .format("airdrop-%Y%m%d-%H%M%S.zip")
        .to_string();
    super::download_files(
        state,
        DownloadRequest {
            paths: Some(names),
            validate_only,
            create_ticket: false,
            ticket: None,
            archive_name: Some(archive_name),
        },
        lease,
    )
    .await
}

fn media_type(request: &Request) -> Option<&'static str> {
    let value = request.headers().get(header::CONTENT_TYPE)?.to_str().ok()?;
    let mime = value.split(';').next()?.trim();
    ["application/json", "application/x-www-form-urlencoded"]
        .into_iter()
        .find(|expected| mime.eq_ignore_ascii_case(expected))
}

fn json_body<T: serde::de::DeserializeOwned>(content: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content))
}

async fn read_body(request: Request, limit: usize) -> Result<Bytes, Response> {
    let encode = match request.headers().get(header::CONTENT_ENCODING) {
        None => "identity",
        Some(value) => value.to_str().unwrap_or_default(),
    };
    let compression = match encode.to_ascii_lowercase().as_str() {
        "identity" => None,
        "gzip" => Some(true),
        "deflate" => Some(false),
        _ => {
            return Err(problem(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported content encoding",
            ));
        }
    };
    let too_large = || problem(StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large");
    let invalid = || problem(StatusCode::BAD_REQUEST, "Invalid request body");
    let wire_limit = if compression.is_some() {
        limit + 4096
    } else {
        limit
    };
    let input = match tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(request.into_body(), wire_limit),
    )
    .await
    {
        Ok(Ok(content)) => content,
        Ok(Err(error)) => {
            use std::error::Error as _;
            if error
                .source()
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
            {
                return Err(too_large());
            }
            return Err(invalid());
        }
        Err(_) => {
            return Err(problem(
                StatusCode::REQUEST_TIMEOUT,
                "Request body timed out",
            ));
        }
    };
    let Some(gzip) = compression else {
        return Ok(input);
    };
    let decoded = tokio::task::spawn_blocking(move || {
        let reader: Box<dyn std::io::Read> = if gzip {
            Box::new(flate2::read::MultiGzDecoder::new(input.as_ref()))
        } else {
            Box::new(flate2::read::ZlibDecoder::new(input.as_ref()))
        };
        let mut decoded = Vec::new();
        reader.take((limit + 1) as u64).read_to_end(&mut decoded)?;
        Ok::<_, std::io::Error>(decoded)
    })
    .await;
    let bytes = match decoded {
        Ok(Ok(bytes)) => bytes,
        _ => return Err(invalid()),
    };
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes.into())
}
