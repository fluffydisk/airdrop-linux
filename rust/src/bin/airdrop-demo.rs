use std::fmt::Write as _;
use std::io::{self, Seek};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use airdrop_workspace::{Workspace, clipboard::MAX_TEXT_BYTES, sort_entries, validate_name};
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, RawQuery, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

const UPLOAD_LIMIT: usize = 100 * 1024 * 1024;
const MULTIPART_OVERHEAD: usize = 16 * 1024;
const STYLE: &str = include_str!("airdrop-demo.css");

struct Demo {
    workspace: Workspace,
    authority: String,
    origin: String,
    base: String,
}

type App = Arc<Demo>;
type Failure = (StatusCode, &'static str);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "Usage: airdrop-demo DIRECTORY [LISTEN_IP:PORT]";
    let mut args = std::env::args_os().skip(1);
    let directory = args.next().ok_or(USAGE)?;
    if directory == "--help" && args.len() == 0 {
        println!("{USAGE}");
        return Ok(());
    }
    let address: SocketAddr = match args.next() {
        Some(value) => value.to_str().ok_or(USAGE)?.parse()?,
        None => "127.0.0.1:6010".parse()?,
    };
    if args.len() != 0 || address.ip().is_unspecified() || address.ip().is_multicast() {
        return Err(USAGE.into());
    }
    let directory = PathBuf::from(directory);
    std::fs::create_dir_all(&directory)?;
    let workspace = Workspace::open(&directory)?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    let address = listener.local_addr()?;
    let authority = if address.port() == 80 {
        match address {
            SocketAddr::V4(address) => address.ip().to_string(),
            SocketAddr::V6(address) => format!("[{}]", address.ip()),
        }
    } else {
        address.to_string()
    };
    let app = Arc::new(Demo {
        workspace,
        origin: format!("http://{authority}"),
        authority,
        base: format!("/{}", uuid::Uuid::new_v4().simple()),
    });
    let router = Router::new()
        .route(&format!("{}/", app.base), get(home))
        .route(&format!("{}/files/{{name}}", app.base), get(download))
        .route(
            &format!("{}/upload", app.base),
            post(upload).layer(DefaultBodyLimit::max(UPLOAD_LIMIT + MULTIPART_OVERHEAD)),
        )
        .route(
            &format!("{}/clipboard", app.base),
            post(save_clipboard).layer(DefaultBodyLimit::max(MAX_TEXT_BYTES + MULTIPART_OVERHEAD)),
        )
        .with_state(app.clone())
        .layer(middleware::from_fn_with_state(app.clone(), guard_request));
    println!("Open {}{}/", app.origin, app.base);
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

async fn guard_request(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        != Some(&app.authority)
        || (request.method() == Method::POST
            && headers
                .get(header::ORIGIN)
                .is_some_and(|origin| origin.to_str().ok() != Some(&app.origin)))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        // Browsers send Origin: null for ordinary POST forms under no-referrer.
        header::HeaderValue::from_static("same-origin"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
    ));
    response
}

async fn home(State(app): State<App>, RawQuery(query): RawQuery) -> Result<Html<String>, Failure> {
    let workspace = app.clone();
    let (mut entries, clipboard) = blocking(move || {
        let clipboard = match workspace.workspace.read_clipboard() {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        Ok((workspace.workspace.list("")?, clipboard))
    })
    .await?;
    entries.retain(|entry| entry.kind == "file");
    sort_entries(&mut entries);

    let base = &app.base;
    let notice = match query.as_deref() {
        Some("saved=file") => "<p class='notice' role='status'>File uploaded.</p>",
        Some("saved=clipboard") => "<p class='notice' role='status'>Clipboard saved.</p>",
        _ => "",
    };
    let mut files = String::new();
    if entries.is_empty() {
        files.push_str("<p class='empty'>No files shared yet.</p>");
    } else {
        files.push_str("<ul>");
        for entry in entries {
            let name = escape(&entry.name);
            let encoded = utf8_percent_encode(&entry.name, NON_ALPHANUMERIC);
            write!(files, "<li><span>{name}<small>{} bytes</small></span><a href='{base}/files/{encoded}' aria-label='Download {name}'>Download</a></li>", entry.size).unwrap();
        }
        files.push_str("</ul>");
    }
    let clipboard = escape(&clipboard);
    Ok(Html(format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Airdrop Linux · Rust demo</title><style>{STYLE}</style></head>
<body><main>
<header><p>Airdrop Linux</p><h1>Shared workspace</h1></header>
{notice}
<section aria-labelledby="files-title"><h2 id="files-title">Files</h2>
<form class="upload" method="post" action="{base}/upload" enctype="multipart/form-data">
<label for="file">Choose a file <small>Up to 100 MiB</small></label>
<input id="file" name="file" type="file" required><button type="submit">Upload</button>
</form>{files}</section>
<section aria-labelledby="clipboard-title"><h2 id="clipboard-title">Shared clipboard</h2>
<form method="post" action="{base}/clipboard" enctype="multipart/form-data">
<label for="text">Text</label><textarea id="text" name="text" rows="4">
{clipboard}</textarea><button type="submit">Save clipboard</button>
</form></section></main></body></html>"#
    )))
}

async fn upload(State(app): State<App>, mut form: Multipart) -> Result<Redirect, Failure> {
    let mut field = form
        .next_field()
        .await
        .map_err(multipart_error)?
        .ok_or(BAD_FORM)?;
    if field.name() != Some("file") {
        return Err(BAD_FORM);
    }
    let name = field.file_name().ok_or(BAD_FORM)?.to_owned();
    validate_name(&name).map_err(file_error)?;
    let mut temporary = tokio::fs::File::from_std(tempfile::tempfile().map_err(file_error)?);
    let mut length = 0;
    while let Some(bytes) = field.chunk().await.map_err(multipart_error)? {
        length += bytes.len();
        if length > UPLOAD_LIMIT {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Choose a file of at most 100 MiB.",
            ));
        }
        temporary.write_all(&bytes).await.map_err(file_error)?;
    }
    drop(field);
    if form.next_field().await.map_err(multipart_error)?.is_some() {
        return Err(BAD_FORM);
    }
    let mut temporary = temporary.into_std().await;
    let destination = app.clone();
    blocking(move || {
        temporary.rewind()?;
        destination.workspace.publish(&name, temporary)?;
        Ok(())
    })
    .await?;
    Ok(Redirect::to(&format!("{}/?saved=file", app.base)))
}

async fn save_clipboard(State(app): State<App>, mut form: Multipart) -> Result<Redirect, Failure> {
    let field = form
        .next_field()
        .await
        .map_err(multipart_error)?
        .ok_or(BAD_FORM)?;
    if field.name() != Some("text") || field.file_name().is_some() {
        return Err(BAD_FORM);
    }
    let text = field.bytes().await.map_err(multipart_error)?;
    if form.next_field().await.map_err(multipart_error)?.is_some() {
        return Err(BAD_FORM);
    }
    let destination = app.clone();
    blocking(move || destination.workspace.replace_clipboard(&text)).await?;
    Ok(Redirect::to(&format!("{}/?saved=clipboard", app.base)))
}

async fn download(State(app): State<App>, Path(name): Path<String>) -> Result<Response, Failure> {
    let file = blocking({
        let name = name.clone();
        move || app.workspace.open_file(&name)
    })
    .await?;
    let length = file.metadata().map_err(file_error)?.len();
    let name = utf8_percent_encode(&name, NON_ALPHANUMERIC);
    let mut response = Response::new(Body::from_stream(ReaderStream::new(
        tokio::fs::File::from_std(file),
    )));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CONTENT_LENGTH, length.into());
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename*=UTF-8''{name}")
            .parse()
            .unwrap(),
    );
    Ok(response)
}

const BAD_FORM: Failure = (StatusCode::BAD_REQUEST, "Invalid form.");
const DISK_FAILURE: Failure = (
    StatusCode::INTERNAL_SERVER_ERROR,
    "Could not access the shared workspace.",
);

fn multipart_error(error: axum::extract::multipart::MultipartError) -> Failure {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "The form exceeds the allowed size.",
        )
    } else {
        BAD_FORM
    }
}

fn file_error(error: io::Error) -> Failure {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory => {
            (StatusCode::NOT_FOUND, "File not found.")
        }
        io::ErrorKind::InvalidInput => (
            StatusCode::BAD_REQUEST,
            "Invalid file name or clipboard text.",
        ),
        io::ErrorKind::FileTooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "The content exceeds the allowed size.",
        ),
        _ => DISK_FAILURE,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| DISK_FAILURE)?
        .map_err(file_error)
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            character => escaped.push(character),
        }
    }
    escaped
}
