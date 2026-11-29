use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use airdrop_workspace::{
    Workspace, archive, clipboard, gateway, maintenance, notifications, push, shared_path,
    subscriptions, trash, ui_assets,
};
use axum::body::Body;
use axum::extract::{Path, Request, State, rejection::PathRejection};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use http_body_util::BodyExt as _;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};

#[path = "airdrop-http/public_api.rs"]
mod public_api;
#[path = "airdrop-http/public_explorer.rs"]
mod public_explorer;
#[path = "airdrop-http/source_config.rs"]
mod source_config;

struct Server {
    workspace: Arc<Workspace>,
    workspace_path: PathBuf,
    ui_root: Option<PathBuf>,
    authority: String,
    directory_identity: String,
    origin: String,
    file_operations: Arc<Semaphore>,
    download_tickets: Mutex<HashMap<String, DownloadTicket>>,
    maintenance_root: Option<PathBuf>,
    trash_lock: std::sync::Mutex<()>,
    subscriptions: Option<Arc<std::sync::Mutex<subscriptions::Store>>>,
    vapid_public_key: Option<String>,
    notification_task: Option<tokio::task::AbortHandle>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Usage: airdrop-http --server [--parent-pipe] | DIRECTORY [PORT] [--managed [PUSH_STATE_DIR]]";
    let first = args.next().ok_or(usage)?;
    if first == "--help" && args.len() == 0 {
        println!("{usage}");
        return Ok(());
    }
    let source = first == "--server";
    let parent_pipe = if source {
        match args.next() {
            Some(flag) if flag == "--parent-pipe" => true,
            None => false,
            _ => return Err(usage.into()),
        }
    } else {
        false
    };
    let settings = if source {
        source_config::Settings::load()?
    } else {
        source_config::Settings::default()
    };
    let (directory, port, managed, push_state_dir, maintenance_root, ui_root) = if source {
        if args.len() != 0 {
            return Err(usage.into());
        }
        let root = settings.root()?;
        let directory = settings
            .path("WATCH_DIR")
            .unwrap_or_else(|| root.join("files"));
        let push_state = settings
            .path("AIRDROP_STATE_DIR")
            .unwrap_or_else(|| root.join("state/push"));
        let ui_root = settings.path("AIRDROP_UI_DIR").unwrap_or_else(|| {
            settings
                .path("AIRDROP_CODE_DIR")
                .unwrap_or_else(|| root.join("app"))
                .join("ui")
        });
        std::fs::create_dir_all(&directory)?;
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&push_state)?;
        let port = settings.text("PORT").as_deref().unwrap_or("6001").parse()?;
        let maintenance_root = settings
            .path("AIRDROP_MAINTENANCE_ROOT")
            .unwrap_or_else(|| {
                if settings.path("AIRDROP_HOME").is_some() {
                    root
                } else {
                    directory
                        .parent()
                        .unwrap_or(std::path::Path::new("."))
                        .to_path_buf()
                }
            });
        (
            directory,
            port,
            false,
            Some(push_state),
            Some(maintenance_root),
            Some(ui_root),
        )
    } else {
        let port = match args.next() {
            Some(value) => value.to_str().ok_or(usage)?.parse()?,
            None => 6002,
        };
        let managed = match args.next() {
            Some(flag) if flag == "--managed" => true,
            None => false,
            _ => return Err(usage.into()),
        };
        let push_state_dir = if managed {
            args.next().map(PathBuf::from)
        } else {
            None
        };
        if args.len() != 0 {
            return Err(usage.into());
        }
        (
            PathBuf::from(first),
            port,
            managed,
            push_state_dir,
            settings.path("AIRDROP_MAINTENANCE_ROOT"),
            settings.path("AIRDROP_UI_DIR"),
        )
    };
    let subscriptions = push_state_dir
        .as_deref()
        .map(subscriptions::Store::open)
        .transpose()?
        .map(|store| Arc::new(std::sync::Mutex::new(store)));
    let push = if subscriptions.is_some() {
        match (
            settings.text("VAPID_PUBLIC_KEY"),
            settings.text("VAPID_PRIVATE_KEY"),
        ) {
            (Some(public), Some(private)) => {
                let sender = push::Sender::new(
                    &public,
                    &private,
                    settings
                        .text("VAPID_CONTACT_EMAIL")
                        .unwrap_or_else(|| "mailto:example@example.com".into()),
                )?;
                Some((public, sender))
            }
            (None, None) if !source => None,
            _ => return Err("Both VAPID keys are required".into()),
        }
    } else {
        None
    };
    let workspace = Arc::new(Workspace::open(&directory)?);
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).await?;
    let authority = listener.local_addr()?.to_string();
    let (vapid_public_key, watcher) = match (push, &subscriptions, push_state_dir) {
        (Some((public, sender)), Some(store), Some(path)) => (
            Some(public),
            Some(notifications::start(
                directory.clone(),
                Arc::clone(&workspace),
                Workspace::open(&path)?,
                Arc::clone(store),
                sender,
            )?),
        ),
        _ => (None, None),
    };
    let state = Arc::new(Server {
        directory_identity: workspace.directory_identity()?,
        workspace,
        workspace_path: directory,
        ui_root,
        origin: format!("http://{authority}"),
        authority,
        file_operations: Arc::new(Semaphore::new(8)),
        download_tickets: Mutex::new(HashMap::new()),
        maintenance_root,
        trash_lock: std::sync::Mutex::new(()),
        subscriptions,
        vapid_public_key,
        notification_task: watcher.as_ref().map(tokio::task::JoinHandle::abort_handle),
    });
    if source {
        let proxy = file_server_proxy(&settings, listener.local_addr()?.port())?;
        let shutdown = if parent_pipe {
            Some(parent_shutdown()?)
        } else {
            None
        };
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        println!(
            "Airdrop API listening on localhost:{}",
            listener.local_addr()?.port()
        );
        axum::serve(listener, gateway_router(state, proxy))
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                    _ = wait_for_parent(shutdown) => {}
                }
                stop_watcher(watcher).await;
            })
            .await?;
        return Ok(());
    }
    let shutdown = if managed {
        Some(parent_shutdown()?)
    } else {
        None
    };
    println!("Listening on {}", state.origin);
    let private_server = axum::serve(
        listener,
        Router::new()
            .route("/ui", any(static_ui))
            .route("/ui/", any(static_ui))
            .route("/ui/{*path}", any(static_ui))
            .route("/health", get(health))
            .route("/vapid-public-key", get(vapid_public_key_response))
            .route("/files/{name}", put(upload))
            .route("/internal/files/{name}", put(upload))
            .route("/internal/explorer/{name}", put(upload))
            .route("/internal/explorer/{name}/{directory}", put(upload))
            .route("/internal/download", post(download))
            .route("/internal/move", post(move_files))
            .route("/internal/copy", post(copy_files))
            .route("/internal/trash", post(trash_operation))
            .route(
                "/internal/clipboard",
                get(clipboard_text)
                    .put(clipboard_text)
                    .delete(clipboard_text),
            )
            .route("/internal/folders", get(folders).post(folders))
            .route("/internal/folders/{directory}", get(folders).post(folders))
            .with_state(state),
    )
    .with_graceful_shutdown(async move {
        wait_for_parent(shutdown).await;
        stop_watcher(watcher).await;
    });
    private_server.await?;
    Ok(())
}

fn file_server_proxy(
    settings: &source_config::Settings,
    public_port: u16,
) -> Result<gateway::Gateway, Box<dyn std::error::Error>> {
    let port = settings
        .text("AIRDROP_FILE_PORT")
        .as_deref()
        .unwrap_or("5000")
        .parse()?;
    if port == 0 || port == public_port {
        return Err(
            "The file server port must be nonzero and differ from the Rust listener ports".into(),
        );
    }
    Ok(gateway::Gateway::new(port))
}

fn gateway_router(state: Arc<Server>, proxy: gateway::Gateway) -> Router {
    Router::new()
        .fallback(public_request)
        .with_state((state, Arc::new(proxy)))
}

async fn stop_watcher(watcher: Option<tokio::task::JoinHandle<()>>) {
    if let Some(watcher) = watcher {
        watcher.abort();
        let _ = watcher.await;
    }
}

fn parent_shutdown() -> io::Result<tokio::sync::watch::Receiver<()>> {
    let (closed, shutdown) = tokio::sync::watch::channel(());
    std::thread::Builder::new()
        .name("parent-lifetime".into())
        .spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            drop(closed);
        })?;
    Ok(shutdown)
}

async fn wait_for_parent(shutdown: Option<tokio::sync::watch::Receiver<()>>) {
    match shutdown {
        Some(mut closed) => {
            let _ = closed.changed().await;
        }
        None => std::future::pending().await,
    }
}

async fn public_request(
    State((state, proxy)): State<(Arc<Server>, Arc<gateway::Gateway>)>,
    mut request: Request,
) -> Response {
    let path = request.uri().path();
    let route = path.split('/').nth(1).unwrap_or_default();
    if route.eq_ignore_ascii_case("ui") {
        let Some(root) = state.ui_root.clone() else {
            return problem(StatusCode::NOT_FOUND, "Application resource unavailable");
        };
        return ui_assets::serve(root, request).await;
    }
    if route.eq_ignore_ascii_case("push") {
        return public_api::serve(state, request).await;
    }
    if path == "/.clipboard.txt"
        && matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::PUT | Method::DELETE
        )
    {
        if !origin_allowed(request.headers()) {
            return problem(StatusCode::FORBIDDEN, "Origin not allowed");
        }
        if !workspace_is_current(&state).await {
            return problem(StatusCode::SERVICE_UNAVAILABLE, "File workspace differs");
        }
        return clipboard_operation(state, request.method().clone(), request.into_body()).await;
    }
    if path.is_empty() || !path.starts_with('/') {
        return problem(StatusCode::BAD_REQUEST, "Invalid request path");
    }
    let lease = if matches!(*request.method(), Method::GET | Method::HEAD) {
        None
    } else {
        match acquire_http_lease(&state).await {
            Ok(lease) => lease.map(Arc::new),
            Err(response) => return response,
        }
    };
    if let Some(lease) = lease.clone() {
        let body = std::mem::take(request.body_mut());
        *request.body_mut() = Body::new(body.map_frame(move |frame| {
            let _ = &lease;
            frame
        }));
    }
    match proxy.forward(request).await {
        Ok(response) if lease.is_none() => response,
        Ok(response) => response.map(|body| {
            Body::new(body.map_frame(move |frame| {
                let _ = &lease;
                frame
            }))
        }),
        Err(_) => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Shared files are temporarily unavailable",
        ),
    }
}

fn origin_allowed(headers: &HeaderMap) -> bool {
    headers.get_all(header::ORIGIN).iter().all(|origin| {
        origin
            .to_str()
            .ok()
            .and_then(|value| url::Url::parse(value).ok())
            .is_some_and(|origin| {
                headers.get(header::HOST).is_some_and(|host| {
                    host == &origin[url::Position::BeforeHost..url::Position::AfterPort]
                })
            })
    })
}

async fn workspace_is_current(state: &Arc<Server>) -> bool {
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || state.workspace.check_path(&state.workspace_path))
        .await
        .is_ok_and(|result| result.is_ok())
}

async fn acquire_http_lease(state: &Server) -> Result<Option<maintenance::Lease>, Response> {
    let root = state.maintenance_root.clone();
    match tokio::task::spawn_blocking(move || root.as_deref().map(maintenance::acquire).transpose())
        .await
    {
        Ok(Ok(lease)) => Ok(lease),
        Ok(Err(maintenance::AcquireError::Updating)) => Err(problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Airdrop is updating. Try again shortly.",
        )),
        _ => Err(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "File operation failed",
        )),
    }
}

async fn static_ui(State(state): State<Arc<Server>>, request: Request) -> Response {
    if let Some(response) = reject_request(&state, request.headers(), request.uri()) {
        return response;
    }
    let Some(root) = state.ui_root.clone() else {
        return problem(StatusCode::NOT_FOUND, "Application resource unavailable");
    };
    ui_assets::serve(root, request).await
}

async fn health(State(state): State<Arc<Server>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    health_response(state).await
}

async fn health_response(state: Arc<Server>) -> Response {
    let push = state
        .notification_task
        .as_ref()
        .is_some_and(|task| !task.is_finished());
    let push_expected = state.vapid_public_key.is_some();
    let share = tokio::task::spawn_blocking(move || {
        state.workspace.check_path(&state.workspace_path)?;
        state.workspace.check_access()
    })
    .await
    .is_ok_and(|result| result.is_ok());
    let status = if share && (!push_expected || push) {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "push": push, "share": share })),
    )
        .into_response()
}

async fn vapid_public_key_response(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    public_key_response(&state)
}

fn public_key_response(state: &Server) -> Response {
    (
        [(header::CACHE_CONTROL, "no-cache")],
        state.vapid_public_key.clone().unwrap_or_default(),
    )
        .into_response()
}

async fn run_file_operation<T: Send + 'static>(
    state: Arc<Server>,
    mutates: bool,
    operation: impl FnOnce(&Server) -> io::Result<T> + Send + 'static,
) -> Result<io::Result<T>, Response> {
    // Keep the lease in the disk worker. A client disconnect can cancel the
    // request future while the worker is still publishing or cleaning up.
    let result = tokio::task::spawn_blocking(move || {
        let _lease = if mutates {
            state
                .maintenance_root
                .as_deref()
                .map(maintenance::acquire)
                .transpose()?
        } else {
            None
        };
        Ok(operation(&state))
    })
    .await;
    match result {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(maintenance::AcquireError::Updating)) => Err(problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Airdrop is updating. Try again shortly.",
        )),
        Ok(Err(maintenance::AcquireError::Io(error))) => {
            eprintln!("Could not acquire the update lease: {error}");
            Err(problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "File operation failed",
            ))
        }
        Err(_) => Err(problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "File operation failed",
        )),
    }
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
    upload_file(state, name, directory, explorer, body).await
}

async fn upload_file(
    state: Arc<Server>,
    name: String,
    directory: String,
    explorer: bool,
    body: Body,
) -> Response {
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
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
    match run_file_operation(state, true, move |state| {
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
        Err(response) => response,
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

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
struct DownloadRequest {
    paths: Option<Vec<String>>,
    #[serde(default)]
    validate_only: bool,
    #[serde(default)]
    create_ticket: bool,
    ticket: Option<String>,
    archive_name: Option<String>,
}

struct DownloadTicket {
    paths: Vec<String>,
    expires: Instant,
}

fn issue_download_ticket(state: &Server, paths: Vec<String>) -> Response {
    let Ok(mut tickets) = state.download_tickets.lock() else {
        return problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Download ticket unavailable",
        );
    };
    let now = Instant::now();
    tickets.retain(|_, ticket| ticket.expires > now);
    if tickets.len() >= 100 {
        return problem(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pending downloads. Try again shortly.",
        );
    }
    let mut bytes = [0; 24];
    if getrandom::fill(&mut bytes).is_err() {
        return problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Download ticket unavailable",
        );
    }
    let mut ticket = String::with_capacity(48);
    for byte in bytes {
        write!(&mut ticket, "{byte:02x}").expect("formatting a string cannot fail");
    }
    let std::collections::hash_map::Entry::Vacant(slot) = tickets.entry(ticket.clone()) else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Download ticket unavailable",
        );
    };
    slot.insert(DownloadTicket {
        paths,
        expires: now + Duration::from_secs(120),
    });
    Json(json!({ "ok": true, "ticket": ticket })).into_response()
}

async fn download(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    uri: Uri,
    request: Result<Json<DownloadRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(request)) = request else {
        return problem(StatusCode::BAD_REQUEST, "Invalid download selection");
    };
    download_files(state, request, None).await
}

async fn download_files(
    state: Arc<Server>,
    request: DownloadRequest,
    lease: Option<maintenance::Lease>,
) -> Response {
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent file operations",
        );
    };
    let DownloadRequest {
        paths,
        validate_only,
        create_ticket,
        ticket,
        archive_name,
    } = request;
    if archive_name
        .as_ref()
        .is_some_and(|name| !valid_archive_name(name))
    {
        return problem(StatusCode::BAD_REQUEST, "Invalid archive name");
    }
    let root_files_only = archive_name.is_some();
    let paths = match (paths, ticket) {
        (Some(paths), None) if !create_ticket || (validate_only && !root_files_only) => paths,
        (None, Some(id)) if !root_files_only && !validate_only && !create_ticket => {
            let Ok(mut tickets) = state.download_tickets.lock() else {
                return problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Download ticket unavailable",
                );
            };
            match tickets.remove(&id) {
                Some(ticket) if ticket.expires > Instant::now() => ticket.paths,
                _ => {
                    return problem(
                        StatusCode::GONE,
                        "This download expired. Select Download again.",
                    );
                }
            }
        }
        _ => return problem(StatusCode::BAD_REQUEST, "Invalid download selection"),
    };
    let workspace = Arc::clone(&state.workspace);
    let ticket_paths = create_ticket.then(|| paths.clone());
    let result = tokio::task::spawn_blocking(move || {
        if !root_files_only {
            return archive::collect(&workspace, &paths);
        }
        let mut seen = std::collections::HashSet::new();
        if paths.is_empty() || paths.len() > 1000 || !paths.iter().all(|name| seen.insert(name)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        paths
            .into_iter()
            .map(|name| {
                let file = workspace.open_file(&name)?;
                Ok(archive::ArchiveEntry {
                    name,
                    file: Some(file),
                })
            })
            .collect()
    })
    .await;
    let mut entries = match result {
        Ok(Ok(entries)) => entries,
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            return problem(StatusCode::NOT_FOUND, "Shared file not found");
        }
        Ok(Err(error))
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::IsADirectory
            ) || matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            return problem(StatusCode::BAD_REQUEST, "Invalid shared path");
        }
        _ => return problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    };
    if let Some(paths) = ticket_paths {
        return issue_download_ticket(&state, paths);
    }
    if validate_only {
        return Json(json!({ "ok": true })).into_response();
    }
    if !root_files_only && entries.len() == 1 && entries[0].file.is_some() {
        let entry = entries.pop().expect("one entry");
        let file = tokio::fs::File::from_std(entry.file.expect("regular file"));
        let name = entry.name.rsplit('/').next().expect("file name");
        let disposition = format!("attachment; filename*=UTF-8''{}", encode_filename(name));
        let stream = ReaderStream::new(file).map(move |chunk| {
            let _ = &permit;
            chunk
        });
        return (
            [
                (header::CONTENT_DISPOSITION, disposition),
                (header::CONTENT_TYPE, "application/octet-stream".into()),
            ],
            Body::from_stream(stream),
        )
            .into_response();
    }
    let (output, input) = tokio::io::duplex(64 * 1024);
    let writer = SyncIoBridge::new(output);
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _lease = lease;
        archive::write(entries, writer).map_err(io::Error::other)
    });
    let stream = ReaderStream::new(input).chain(futures_util::stream::once(async move {
        task.await.map_err(io::Error::other)??;
        Ok(axum::body::Bytes::new())
    }));
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    (
        [
            (
                header::CONTENT_DISPOSITION,
                match archive_name {
                    Some(name) => format!("attachment; filename=\"{name}\""),
                    None => format!("attachment; filename=airdrop-{timestamp}.zip"),
                },
            ),
            (header::CONTENT_TYPE, "application/zip".into()),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

fn valid_archive_name(name: &str) -> bool {
    name.strip_prefix("airdrop-")
        .and_then(|name| name.strip_suffix(".zip"))
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(date, time)| {
            date.len() == 8
                && time.len() == 6
                && date
                    .bytes()
                    .chain(time.bytes())
                    .all(|byte| byte.is_ascii_digit())
        })
}

#[derive(serde::Deserialize)]
struct MoveRequest {
    #[serde(default)]
    directory: String,
    paths: Vec<String>,
}

async fn move_files(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    uri: Uri,
    request: Result<Json<MoveRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(request)) = request else {
        return problem(StatusCode::BAD_REQUEST, "Invalid move selection");
    };
    move_selection(state, request).await
}

async fn move_selection(state: Arc<Server>, request: MoveRequest) -> Response {
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent file operations",
        );
    };
    match run_file_operation(state, true, move |state| {
        let _permit = permit;
        state
            .workspace
            .move_files(&request.directory, &request.paths)
    })
    .await
    {
        Err(response) => response,
        Ok(Ok(results)) => Json(results).into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            problem(StatusCode::NOT_FOUND, "Shared file or folder not found")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
            problem(StatusCode::CONFLICT, "A file with this name already exists")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidInput => {
            problem(StatusCode::BAD_REQUEST, &error.to_string())
        }
        Ok(Err(error)) if matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) => {
            problem(StatusCode::BAD_REQUEST, "Invalid shared path")
        }
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

#[derive(serde::Deserialize)]
struct CopyRequest {
    #[serde(default)]
    directory: String,
    paths: Vec<String>,
    name: String,
}

async fn copy_files(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    uri: Uri,
    request: Result<Json<CopyRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(request)) = request else {
        return problem(StatusCode::BAD_REQUEST, "Invalid copy selection");
    };
    copy_selection(state, request).await
}

async fn copy_selection(state: Arc<Server>, request: CopyRequest) -> Response {
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent file operations",
        );
    };
    match run_file_operation(state, true, move |state| {
        let _permit = permit;
        state
            .workspace
            .copy_files(&request.directory, &request.paths, &request.name)
    })
    .await
    {
        Err(response) => response,
        Ok(Ok(result)) => (StatusCode::CREATED, Json(result)).into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            problem(StatusCode::NOT_FOUND, "Shared file or folder not found")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::AlreadyExists => problem(
            StatusCode::CONFLICT,
            "Selected items have conflicting names",
        ),
        Ok(Err(error))
            if error.kind() == io::ErrorKind::InvalidInput
                || matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            problem(StatusCode::BAD_REQUEST, "Invalid shared path or name")
        }
        Ok(Err(error)) if error.raw_os_error() == Some(rustix::io::Errno::NOSPC.raw_os_error()) => {
            problem(StatusCode::INSUFFICIENT_STORAGE, "File operation failed")
        }
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum TrashRequest {
    List,
    Move { paths: Vec<String> },
    Restore { id: String },
    Delete { ids: Vec<String> },
}

async fn trash_operation(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    uri: Uri,
    request: Result<Json<TrashRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(request)) = request else {
        return problem(StatusCode::BAD_REQUEST, "Invalid trash request");
    };
    change_trash(state, request).await
}

async fn change_trash(state: Arc<Server>, request: TrashRequest) -> Response {
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent file operations",
        );
    };
    let mutates = !matches!(request, TrashRequest::List);
    match run_file_operation(state, mutates, move |state| {
        let _permit = permit;
        let _lock = state
            .trash_lock
            .lock()
            .map_err(|_| io::Error::other("trash lock poisoned"))?;
        let root = &state.workspace;
        match request {
            TrashRequest::List => Ok(json!({ "entries": trash::list(root)? })),
            TrashRequest::Move { paths } => {
                Ok(json!({ "results": trash::move_to_trash(root, &paths)? }))
            }
            TrashRequest::Restore { id } => Ok(json!(trash::restore(root, &id)?)),
            TrashRequest::Delete { ids } => {
                trash::delete(root, &ids)?;
                Ok(json!({ "ok": true }))
            }
        }
    })
    .await
    {
        Err(response) => response,
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => problem(
            StatusCode::NOT_FOUND,
            "Trash item or shared folder not found",
        ),
        Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidInput => {
            problem(StatusCode::BAD_REQUEST, &error.to_string())
        }
        Ok(Err(error)) if matches!(error.raw_os_error(), Some(code) if code == rustix::io::Errno::NOTDIR.raw_os_error() || code == rustix::io::Errno::LOOP.raw_os_error()) => {
            problem(StatusCode::BAD_REQUEST, "Invalid trash path")
        }
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "File operation failed"),
    }
}

async fn clipboard_text(
    State(state): State<Arc<Server>>,
    headers: HeaderMap,
    uri: Uri,
    method: Method,
    body: Body,
) -> Response {
    if let Some(response) = reject_request(&state, &headers, &uri) {
        return response;
    }
    clipboard_operation(state, method, body).await
}

async fn clipboard_operation(state: Arc<Server>, method: Method, body: Body) -> Response {
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent file operations",
        );
    };
    let bytes = if method == Method::PUT {
        match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            axum::body::to_bytes(body, clipboard::MAX_TEXT_BYTES),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(error)) => {
                use std::error::Error as _;
                if error
                    .source()
                    .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
                {
                    return problem(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Clipboard text must be at most 1 MiB.",
                    );
                }
                return problem(StatusCode::BAD_REQUEST, "Incomplete clipboard upload");
            }
            Err(_) => return problem(StatusCode::REQUEST_TIMEOUT, "Clipboard upload timed out"),
        }
    } else {
        axum::body::Bytes::new()
    };
    let mutates = matches!(method, Method::PUT | Method::DELETE);
    match run_file_operation(state, mutates, move |state| {
        let _permit = permit;
        let workspace = &state.workspace;
        if method == Method::PUT {
            workspace.replace_clipboard(&bytes)?;
            return Ok(StatusCode::CREATED.into_response());
        }
        if method == Method::DELETE {
            workspace.delete_clipboard()?;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        Ok((
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            workspace.read_clipboard()?,
        )
            .into_response())
    })
    .await
    {
        Err(response) => response,
        Ok(Ok(response)) => response,
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            problem(StatusCode::NOT_FOUND, "Clipboard is empty")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::FileTooLarge => problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Clipboard text must be at most 1 MiB.",
        ),
        Ok(Err(error))
            if error.kind() == io::ErrorKind::InvalidInput
                || error.kind() == io::ErrorKind::IsADirectory
                || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            problem(StatusCode::BAD_REQUEST, "Invalid clipboard text or file")
        }
        _ => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Clipboard operation failed",
        ),
    }
}

async fn store_subscription(state: Arc<Server>, subscription: serde_json::Value) -> Response {
    let Some(store) = state.subscriptions.clone() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Push subscription store is unavailable",
        );
    };
    let Ok(permit) = Arc::clone(&state.file_operations).try_acquire_owned() else {
        return problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many concurrent file operations",
        );
    };
    match run_file_operation(state, true, move |_| {
        let _permit = permit;
        store
            .lock()
            .map_err(|_| io::Error::other("subscription lock poisoned"))?
            .upsert(subscription)?;
        Ok(json!({ "ok": true }))
    })
    .await
    {
        Err(response) => response,
        Ok(Ok(result)) => (StatusCode::CREATED, Json(result)).into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidInput => {
            problem(StatusCode::BAD_REQUEST, "Invalid push subscription")
        }
        _ => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Push subscription operation failed",
        ),
    }
}

fn encode_filename(name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 15) as usize] as char);
        }
    }
    encoded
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
    list_or_create_folder(state, relative, name, false).await
}

async fn list_or_create_folder(
    state: Arc<Server>,
    relative: String,
    name: Option<String>,
    sort: bool,
) -> Response {
    match run_file_operation(state, name.is_some(), move |state| {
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
            let mut entries = directory.list(&relative)?;
            if sort {
                public_explorer::sort_entries(&mut entries);
            }
            Ok((StatusCode::OK, json!({ "entries": entries })))
        }
    })
    .await
    {
        Err(response) => response,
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
