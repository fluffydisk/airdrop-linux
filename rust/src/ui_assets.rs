use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, body::Body};
use percent_encoding::percent_decode_str;
use serde_json::json;
use tower_http::services::ServeFile;

use crate::Workspace;

pub async fn serve(root: PathBuf, mut request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            Json(json!({ "error": "Application files are read-only" })),
        )
            .into_response();
    }
    let raw_path = request.uri().path();
    let path = raw_path.strip_prefix("/ui").expect("UI route prefix");
    let redirect = match request.uri().query() {
        Some(query) => format!("{raw_path}/?{query}"),
        None => format!("{raw_path}/"),
    };
    let Ok(path) = percent_decode_str(path).decode_utf8() else {
        return problem(StatusCode::BAD_REQUEST);
    };
    let path = path.into_owned();
    let asset = tokio::task::spawn_blocking(move || resolve(&root, &path)).await;
    let (file, name) = match asset {
        Ok(Ok(Some(asset))) => asset,
        Ok(Ok(None)) => {
            return (
                StatusCode::MOVED_PERMANENTLY,
                [(header::LOCATION, redirect)],
            )
                .into_response();
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
            return problem(StatusCode::FORBIDDEN);
        }
        Ok(Err(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidInput
            ) || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            return problem(StatusCode::NOT_FOUND);
        }
        _ => return problem(StatusCode::INTERNAL_SERVER_ERROR),
    };

    let Ok(metadata) = file.metadata() else {
        return problem(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    let etag = modified.and_then(|modified| {
        HeaderValue::from_str(&format!(
            "W/\"{:x}-{:x}\"",
            metadata.len(),
            modified.as_millis()
        ))
        .ok()
    });
    if request.headers().contains_key(header::IF_MATCH) {
        if !matches_etag(request.headers(), header::IF_MATCH, etag.as_ref()) {
            return problem(StatusCode::PRECONDITION_FAILED);
        }
        request.headers_mut().remove(header::IF_UNMODIFIED_SINCE);
    }
    if request.headers().contains_key(header::IF_NONE_MATCH) {
        if let Some(since) = parse_date(request.headers().get(header::IF_UNMODIFIED_SINCE))
            && modified.is_some_and(|time| time.as_secs() > since)
        {
            return problem(StatusCode::PRECONDITION_FAILED);
        }
        if matches_etag(request.headers(), header::IF_NONE_MATCH, etag.as_ref()) {
            return cache_headers(StatusCode::NOT_MODIFIED.into_response(), etag);
        }
        request.headers_mut().remove(header::IF_MODIFIED_SINCE);
    }
    let headers = request.headers();
    let stale = headers.get(header::IF_RANGE).is_some_and(|value| {
        Some(value) != etag.as_ref()
            && !parse_date(Some(value))
                .is_some_and(|since| modified.is_some_and(|time| time.as_secs() <= since))
    });
    let unsupported_range = headers
        .get(header::RANGE)
        .and_then(|header| header.to_str().ok())
        .is_some_and(|range| !range.starts_with("bytes=") || range.contains(','));
    if stale || unsupported_range {
        request.headers_mut().remove(header::RANGE);
    }

    let mime = mime_guess::from_path(name).first_or_octet_stream();
    let descriptor = format!("/proc/self/fd/{}", file.as_raw_fd());
    let response = ServeFile::new_with_mime(descriptor, &mime)
        .try_call(request)
        .await;
    // Hold the original file open while ServeFile opens its own descriptor.
    drop(file);
    match response {
        Ok(response) => cache_headers(response.map(Body::new), etag),
        Err(_) => problem(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn matches_etag(headers: &HeaderMap, name: HeaderName, etag: Option<&HeaderValue>) -> bool {
    let tag = etag
        .and_then(|tag| tag.to_str().ok())
        .map(|tag| tag.trim_start_matches("W/"));
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|candidate| candidate == "*" || Some(candidate.trim_start_matches("W/")) == tag)
}

fn parse_date(value: Option<&HeaderValue>) -> Option<u64> {
    let date = httpdate::parse_http_date(value?.to_str().ok()?).ok()?;
    Some(date.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn resolve(root: &Path, path: &str) -> io::Result<Option<(File, String)>> {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.iter().any(|part| {
        part.starts_with('.')
            || part
                .bytes()
                .any(|byte| matches!(byte, b'\\' | 0..=31 | 127))
    }) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let root = Workspace::open(root)?;
    if path.is_empty() {
        return Ok(None);
    }
    let (name, parents) = if path.ends_with('/') {
        ("index.html", parts.as_slice())
    } else {
        let (name, parents) = parts.split_last().ok_or(io::ErrorKind::NotFound)?;
        (*name, parents)
    };
    let parent = if parents.is_empty() {
        root
    } else {
        root.open_subdirectory(parents.iter().copied())?
    };
    match parent.open_regular_file(name) {
        Ok(file) => Ok(Some((file, name.into()))),
        Err(error) if error.kind() == io::ErrorKind::IsADirectory && !path.ends_with('/') => {
            Ok(None)
        }
        Err(error) if error.kind() == io::ErrorKind::IsADirectory => {
            Err(io::ErrorKind::NotFound.into())
        }
        Err(error) => Err(error),
    }
}

fn cache_headers(mut response: Response, etag: Option<HeaderValue>) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Some(etag) = etag {
        headers.insert(header::ETAG, etag);
    }
    response
}

fn problem(status: StatusCode) -> Response {
    (
        status,
        Json(json!({ "error": "Application resource unavailable" })),
    )
        .into_response()
}
