use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Desktop, SystemTailscale};

const OLD_HTML: &str = include_str!("../../../../desktop/index.html");
const OLD_CSS: &str = include_str!("../../../../desktop/style.css");
const EXPLORER: &str = include_str!("../../../../ui/explorer.css");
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
            get(|| async { ([("content-type", "text/css")], OLD_CSS) }),
        )
        .route(
            "/explorer.css",
            get(|| async { ([("content-type", "text/css")], EXPLORER) }),
        )
        .route(
            "/desktop.js",
            get(|| async { ([("content-type", "text/javascript")], SCRIPT) }),
        )
        .route("/state", get(snapshot))
        .route("/action", post(action))
        .with_state(Bridge {
            origin: origin.clone(),
            mailbox,
        });
    let router = Router::new().nest(&format!("{prefix}/"), router);
    app.runtime.spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let mut display = Command::new(shell.join("electron"))
        .arg(shell.join("resources/app"))
        .env("AIRDROP_CLASSIC_URL", format!("{origin}{prefix}/"))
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
    let icons = OLD_HTML
        .split_once("<svg class=\"svg-library\"")
        .unwrap()
        .1
        .split_once("</defs></svg>")
        .unwrap()
        .0;
    let html = PAGE.replace(
        "<!-- ICONS -->",
        &format!("<svg class=\"svg-library\"{icons}</defs></svg>"),
    );
    (
        [
            (
                "content-security-policy",
                "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            ),
            ("referrer-policy", "no-referrer"),
        ],
        Html(html),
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
    if headers
        .get("origin")
        .and_then(|origin| origin.to_str().ok())
        != Some(bridge.origin.as_str())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let (tx, rx) = oneshot::channel();
    bridge
        .mailbox
        .send(Request::Action(action, tx))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rx.await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(StatusCode::NO_CONTENT)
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
        "theme": app.preferences.theme.as_deref().unwrap_or("dark"),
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
