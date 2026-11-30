use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use airdrop_workspace::{StoredFile, Workspace, demo};
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Desktop, SystemTailscale, updates};

const STYLE: &str = include_str!("classic.css");
const PAGE: &str = include_str!("classic.html");
const SCRIPT: &str = include_str!("classic.js");

enum Request {
    Snapshot(oneshot::Sender<Value>),
    Action(Action, oneshot::Sender<()>),
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
enum Action {
    Connect,
    Disconnect,
    Local,
    Login,
    Dns,
    Updates,
    UpdateFlatpak,
    Folder,
    Browser,
    Choose,
    Drop { paths: Vec<PathBuf> },
    SaveFile { name: String },
    SaveClipboard { text: String },
    Theme { theme: String },
}

#[derive(Clone)]
struct Bridge {
    origin: String,
    mailbox: mpsc::Sender<Request>,
    store: Arc<Workspace>,
}

pub fn run(mut app: Desktop, shell: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let listener = app
        .runtime
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))?;
    let origin = format!("http://{}", listener.local_addr()?);
    let prefix = format!("/{}", uuid::Uuid::new_v4().simple());
    let (mailbox, requests) = mpsc::channel();
    let router = Router::new()
        .route("/", get(page))
        .route(
            "/style.css",
            get(|| async { ([("content-type", "text/css")], STYLE) }),
        )
        .route(
            "/desktop.js",
            get(|| async { ([("content-type", "text/javascript")], SCRIPT) }),
        )
        .route("/state", get(snapshot))
        .route("/action", post(action))
        .route(
            "/upload",
            post(upload).layer(DefaultBodyLimit::max(demo::UPLOAD_FORM_LIMIT)),
        )
        .with_state(Bridge {
            origin: origin.clone(),
            mailbox,
            store: app.store.clone(),
        });
    let router = Router::new().nest(&format!("{prefix}/"), router);
    app.runtime.spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let mut display = Command::new(shell.join("electron"))
        .arg(shell.join("resources/app"))
        .env("AIRDROP_CLASSIC_URL", format!("{origin}{prefix}/"))
        .env("AIRDROP_CLASSIC_FILES", app.folder.canonicalize()?)
        .spawn()?;
    while display.try_wait()?.is_none() {
        app.poll();
        app.refresh_workspace(true);
        match requests.recv_timeout(Duration::from_millis(250)) {
            Ok(Request::Snapshot(answer)) => {
                let _ = answer.send(state(&app));
            }
            Ok(Request::Action(action, answer)) => {
                apply(&mut app, action);
                let _ = answer.send(());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

async fn page() -> impl IntoResponse {
    (
        [
            (
                "content-security-policy",
                "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            ),
            ("referrer-policy", "no-referrer"),
        ],
        Html(PAGE),
    )
}

async fn snapshot(State(bridge): State<Bridge>) -> Result<Json<Value>, StatusCode> {
    let (tx, rx) = oneshot::channel();
    bridge
        .mailbox
        .send(Request::Snapshot(tx))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(rx.await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?))
}

async fn action(
    State(bridge): State<Bridge>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Result<StatusCode, StatusCode> {
    check_origin(&bridge, &headers)?;
    let (tx, rx) = oneshot::channel();
    bridge
        .mailbox
        .send(Request::Action(action, tx))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rx.await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(StatusCode::NO_CONTENT)
}

fn check_origin(bridge: &Bridge, headers: &HeaderMap) -> Result<(), StatusCode> {
    if headers
        .get("origin")
        .and_then(|origin| origin.to_str().ok())
        != Some(bridge.origin.as_str())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

async fn upload(
    State(bridge): State<Bridge>,
    headers: HeaderMap,
    form: Multipart,
) -> Result<Json<StoredFile>, (StatusCode, &'static str)> {
    check_origin(&bridge, &headers).map_err(|status| (status, "Invalid workspace origin."))?;
    demo::receive_upload(bridge.store, form).await.map(Json)
}

fn state(app: &Desktop) -> Value {
    static DEVICE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|name| name.trim().to_owned())
            .unwrap_or_else(|_| "This computer".into())
    });
    let warning = match *app.system_tailscale.borrow() {
        SystemTailscale::Running => {
            "System Tailscale is already connected. Its routes or DNS settings may interfere with Airdrop."
        }
        SystemTailscale::Detected => {
            "System Tailscale was detected. Check whether its connection is active if sharing fails."
        }
        SystemTailscale::Inactive => "",
    };
    json!({
        "onboarded": app.preferences.onboarded, "connecting": app.connection.is_some(),
        "message": app.event.message, "state": app.event.state, "notice": app.notice,
        "login": app.event.login_url().is_some(),
        "share": app.event.share_url(&app.path).map(|url| url.to_string()),
        "direct": app.event.direct_url(&app.path).map(|url| url.to_string()),
        "files": app.files, "clipboard": app.clipboard, "warning": warning,
        "device": &*DEVICE,
        "version": env!("CARGO_PKG_VERSION"),
        "flatpakUpdate": updates::is_flatpak().then(|| app.update.as_ref()
            .map_or(updates::Update::Ready, |update| *update.borrow())),
        "theme": app.preferences.theme.as_deref().unwrap_or("light"),
    })
}

fn apply(app: &mut Desktop, action: Action) {
    match action {
        Action::Connect => app.connect(),
        Action::Disconnect => app.disconnect(),
        Action::Local => {
            app.preferences.onboarded = true;
            app.save_preferences();
        }
        Action::Login => {
            if let Some(url) = app.event.login_url() {
                app.open(url.as_str());
            }
        }
        Action::Dns => app.open("https://login.tailscale.com/admin/dns"),
        Action::Updates => app.open("https://github.com/fluffydisk/airdrop-linux/releases/latest"),
        Action::UpdateFlatpak => app.update_flatpak(),
        Action::Folder => app.open(app.folder.clone()),
        Action::Browser => app.open(format!("{}{}", app.origin, app.path)),
        Action::Choose => app.add_files(None),
        Action::Drop { paths } => app.add_files(Some(paths)),
        Action::SaveFile { name } => app.save_file(name),
        Action::SaveClipboard { text } => {
            app.notice = match app.store.replace_clipboard(text.as_bytes()) {
                Ok(()) => {
                    app.clipboard_revision = app.clipboard_revision.wrapping_add(1);
                    app.clipboard = text.clone();
                    app.clipboard_saved = text;
                    "Clipboard saved.".into()
                }
                Err(error) => format!("Could not save clipboard. {error}"),
            };
        }
        Action::Theme { theme } => {
            if matches!(theme.as_str(), "light" | "dark") {
                app.preferences.theme = Some(theme);
                app.save_preferences();
            }
        }
    }
}
