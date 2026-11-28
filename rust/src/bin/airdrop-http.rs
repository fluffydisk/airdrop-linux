use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;

use airdrop_workspace::{Workspace, shared_path};
use axum::body::Body;
use axum::extract::{Path, State, rejection::PathRejection};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};

struct Server {
    workspace: Workspace,
    authority: String,
    directory_identity: String,
    origin: String,
    uploads: Arc<Semaphore>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Usage: airdrop-http DIRECTORY [PORT]";
    let directory = args.next().ok_or(usage)?;
    if directory == "--help" && args.len() == 0 {
        println!("{usage}");
        return Ok(());
    }
    let port = match args.next() {
        Some(value) => value.to_str().ok_or(usage)?.parse()?,
        None => 6002,
    };
    if args.len() != 0 {
        return Err(usage.into());
    }
    let workspace = Workspace::open(&PathBuf::from(directory))?;
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).await?;
    let authority = listener.local_addr()?.to_string();
    let state = Arc::new(Server {
        directory_identity: workspace.directory_identity()?,
        workspace,
        origin: format!("http://{authority}"),
        authority,
        uploads: Arc::new(Semaphore::new(8)),
    });
    println!("Listening on {}", state.origin);
    axum::serve(
        listener,
        Router::new()
            .route("/files/{name}", put(upload))
            .route("/internal/files/{name}", put(upload))
            .route("/internal/explorer/{name}", put(upload))
            .route("/internal/explorer/{name}/{directory}", put(upload))
            .route("/internal/download/{name}", get(download))
            .route("/internal/download/{name}/{directory}", get(download))
            .route("/internal/folders", get(folders).post(folders))
            .route("/internal/folders/{directory}", get(folders).post(folders))
            .with_state(state),
    )
    .await?;
    Ok(())
}

async fn upload(
    State(state): State<Arc<Server>>,
    path: Result<Path<HashMap<String, String>>, PathRejection>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Path(mut parameters)) = path else {
        return problem(StatusCode::BAD_REQUEST, "Invalid file name");
    };
    let name = parameters.remove("name").unwrap_or_default();
    let directory = parameters.remove("directory").unwrap_or_default();
    let explorer = uri.path().starts_with("/internal/explorer/");
    let Ok(permit) = Arc::clone(&state.uploads).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent uploads",
        );
    };

    // Bound the wait for each chunk while letting the HTTP parser report
    // truncated bodies. A stream error causes Workspace to discard staging.
    let stream = futures_util::stream::unfold(body.into_data_stream(), |mut body| async {
        match tokio::time::timeout(std::time::Duration::from_secs(30), body.next()).await {
            Ok(next) => next.map(|chunk| {
                (
                    chunk.map_err(|error| io::Error::new(io::ErrorKind::UnexpectedEof, error)),
                    body,
                )
            }),
            Err(_) => Some((Err(io::ErrorKind::TimedOut.into()), body)),
        }
    });
    let reader = SyncIoBridge::new(StreamReader::new(Box::pin(stream)));
    match tokio::task::spawn_blocking(move || -> io::Result<_> {
        let _permit = permit;
        let stored = if directory.is_empty() {
            state.workspace.publish(&name, reader)?
        } else {
            state
                .workspace
                .subdirectory(&directory)?
                .publish(&name, reader)?
        };
        if explorer {
            Ok(json!({ "name": stored.name, "size": stored.size, "directory": directory }))
        } else {
            Ok(json!(stored))
        }
    })
    .await
    {
        Ok(Ok(stored)) => (StatusCode::CREATED, Json(stored)).into_response(),
        Ok(Err(error)) if explorer && error.kind() == io::ErrorKind::NotFound => {
            problem(StatusCode::NOT_FOUND, "Shared folder not found")
        }
        Ok(Err(error))
            if explorer
                && matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            problem(StatusCode::BAD_REQUEST, "Invalid shared folder")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidInput => {
            problem(StatusCode::BAD_REQUEST, "Invalid file name")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
            problem(StatusCode::BAD_REQUEST, "Incomplete upload")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::TimedOut => {
            problem(StatusCode::REQUEST_TIMEOUT, "Upload timed out")
        }
        Ok(Err(error)) if error.raw_os_error() == Some(rustix::io::Errno::NOSPC.raw_os_error()) => {
            problem(StatusCode::INSUFFICIENT_STORAGE, "File operation failed")
        }
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

async fn download(
    State(state): State<Arc<Server>>,
    path: Result<Path<HashMap<String, String>>, PathRejection>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Path(mut parameters)) = path else {
        return problem(StatusCode::BAD_REQUEST, "Invalid shared path");
    };
    let name = parameters.remove("name").unwrap_or_default();
    let directory = parameters.remove("directory").unwrap_or_default();
    match tokio::task::spawn_blocking(move || {
        if directory.is_empty() {
            state.workspace.open_file(&name)
        } else {
            state.workspace.subdirectory(&directory)?.open_file(&name)
        }
    })
    .await
    {
        Ok(Ok(file)) => (
            [(header::CONTENT_TYPE, "application/octet-stream")],
            Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file))),
        )
            .into_response(),
        // The gateway still prepares archives when a directory is selected.
        Ok(Err(error)) if error.kind() == io::ErrorKind::IsADirectory => {
            problem(StatusCode::CONFLICT, "Directory requires an archive")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            problem(StatusCode::NOT_FOUND, "Shared file not found")
        }
        Ok(Err(error))
            if error.kind() == io::ErrorKind::InvalidInput
                || matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            problem(StatusCode::BAD_REQUEST, "Invalid shared path")
        }
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

fn reject_request(state: &Server, headers: &HeaderMap, uri: &Uri) -> Option<Response> {
    // Accept only the actual loopback authority to prevent DNS rebinding.
    if headers
        .get(header::HOST)
        .is_none_or(|host| host != state.authority.as_str())
        || headers
            .get_all(header::ORIGIN)
            .iter()
            .any(|origin| origin != state.origin.as_str())
    {
        return Some(problem(StatusCode::FORBIDDEN, "Origin not allowed"));
    }
    if uri.path().starts_with("/internal/")
        && headers
            .get("x-airdrop-workspace")
            .is_none_or(|directory| directory != state.directory_identity.as_str())
    {
        return Some(problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "File workspace differs",
        ));
    }
    None
}

#[derive(serde::Deserialize)]
struct FolderRequest {
    name: String,
}

async fn folders(
    State(state): State<Arc<Server>>,
    path: Result<Path<HashMap<String, String>>, PathRejection>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    body: Body,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Path(mut parameters)) = path else {
        return problem(StatusCode::BAD_REQUEST, "Invalid shared folder");
    };
    let relative = parameters.remove("directory").unwrap_or_default();
    let name = if method == Method::POST {
        let Ok(bytes) = axum::body::to_bytes(body, 4096).await else {
            return problem(StatusCode::BAD_REQUEST, "Invalid folder name");
        };
        let Ok(request) = serde_json::from_slice::<FolderRequest>(&bytes) else {
            return problem(StatusCode::BAD_REQUEST, "Invalid folder name");
        };
        Some(request.name)
    } else {
        None
    };
    match tokio::task::spawn_blocking(move || -> io::Result<_> {
        let child;
        let directory = if relative.is_empty() {
            &state.workspace
        } else {
            child = state.workspace.subdirectory(&relative)?;
            &child
        };
        if let Some(name) = name {
            let name = directory.create_directory(&name)?;
            Ok((
                StatusCode::CREATED,
                json!({ "path": shared_path(&relative, &name), "name": name }),
            ))
        } else {
            Ok((
                StatusCode::OK,
                json!({ "entries": directory.list(&relative)? }),
            ))
        }
    })
    .await
    {
        Ok(Ok((status, result))) => (status, Json(result)).into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            problem(StatusCode::NOT_FOUND, "Shared folder not found")
        }
        Ok(Err(error))
            if error.kind() == io::ErrorKind::InvalidInput
                || matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            problem(StatusCode::BAD_REQUEST, "Invalid shared folder or name")
        }
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

fn problem(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
