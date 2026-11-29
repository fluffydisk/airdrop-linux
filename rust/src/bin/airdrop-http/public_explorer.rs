use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use airdrop_workspace::{Entry, validate_name};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use icu_collator::{Collator, options::CollatorOptions};
use percent_encoding::percent_decode_str;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::public_api::{json_body, media_type, read_body};
use super::{DownloadRequest, Server, TrashRequest, problem};

pub fn sort_entries(entries: &mut [Entry]) {
    let locale = ["LC_ALL", "LC_COLLATE", "LANG"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .and_then(|locale| {
            locale
                .split(['.', '@'])
                .next()?
                .replace('_', "-")
                .parse::<icu_locale_core::Locale>()
                .ok()
        })
        .unwrap_or_else(|| "en-US".parse().expect("known locale"));
    let collator = Collator::try_new(locale.into(), CollatorOptions::default()).ok();
    entries.sort_by(|a, b| {
        (b.kind == "directory")
            .cmp(&(a.kind == "directory"))
            .then_with(|| {
                collator.as_ref().map_or_else(
                    || a.name.cmp(&b.name),
                    |sort| sort.compare(&a.name, &b.name),
                )
            })
    });
}

type Query<'a> = HashMap<Cow<'a, str>, Option<Cow<'a, str>>>;

pub async fn serve(state: Arc<Server>, route: &str, request: Request) -> Response {
    if !super::workspace_is_current(&state).await {
        return problem(StatusCode::SERVICE_UNAVAILABLE, "File workspace differs");
    }
    let mut query = Query::new();
    for (key, value) in
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
    {
        if let Some((name, _)) = key.split_once('[') {
            query.insert(Cow::Owned(name.to_owned()), None);
            continue;
        }
        query
            .entry(key)
            .and_modify(|previous| *previous = None)
            .or_insert(Some(value));
    }
    let bad = || problem(StatusCode::BAD_REQUEST, "Invalid shared path or selection");
    let parts = route.split('/').collect::<Vec<_>>();
    let route = parts[0].to_ascii_lowercase();
    let read = matches!(*request.method(), Method::GET | Method::HEAD);
    match (request.method().clone(), route.as_str(), parts.as_slice()) {
        (_, "", [_]) if read => {
            let directory = match query.get("directory") {
                None => String::new(),
                Some(Some(value)) => value.to_string(),
                Some(None) => return bad(),
            };
            super::list_or_create_folder(state, directory, None, true).await
        }
        (Method::PUT, "file", [_]) => {
            let directory = match query.remove("directory") {
                None => String::new(),
                Some(Some(value)) => value.into_owned(),
                Some(None) => return bad(),
            };
            let Some(Some(name)) = query.remove("name") else {
                return problem(StatusCode::BAD_REQUEST, "Invalid file name");
            };
            if validate_name(&name).is_err() {
                return problem(StatusCode::BAD_REQUEST, "Invalid file name");
            }
            super::upload_file(
                state,
                name.into_owned(),
                directory,
                true,
                request.into_body(),
            )
            .await
        }
        (Method::POST, "directories", [_]) => {
            #[derive(serde::Deserialize)]
            struct NewDirectory {
                #[serde(default)]
                directory: String,
                name: String,
            }
            match read_json::<NewDirectory>(request).await {
                Ok(input) => {
                    super::list_or_create_folder(state, input.directory, Some(input.name), true)
                        .await
                }
                Err(response) => response,
            }
        }
        (Method::POST, "move", [_]) => match read_json(request).await {
            Ok(input) => super::move_selection(state, input).await,
            Err(response) => response,
        },
        (Method::POST, "copy", [_]) => match read_json(request).await {
            Ok(input) => super::copy_selection(state, input).await,
            Err(response) => response,
        },
        (_, "trash", [_]) if read => super::change_trash(state, TrashRequest::List).await,
        (Method::POST, "trash", [_]) => {
            #[derive(serde::Deserialize)]
            struct Selection {
                paths: Vec<String>,
            }
            match read_json::<Selection>(request).await {
                Ok(input) => {
                    super::change_trash(state, TrashRequest::Move { paths: input.paths }).await
                }
                Err(response) => response,
            }
        }
        (Method::POST, "trash", [_, action]) if action.eq_ignore_ascii_case("delete") => {
            #[derive(serde::Deserialize)]
            struct Selection {
                ids: Vec<String>,
            }
            match read_json::<Selection>(request).await {
                Ok(input) => {
                    super::change_trash(state, TrashRequest::Delete { ids: input.ids }).await
                }
                Err(response) => response,
            }
        }
        (Method::POST, "trash", [_, id, action]) if action.eq_ignore_ascii_case("restore") => {
            let Ok(id) = percent_decode_str(id).decode_utf8() else {
                return bad();
            };
            super::change_trash(
                state,
                TrashRequest::Restore {
                    id: id.into_owned(),
                },
            )
            .await
        }
        (_, "download", [_]) if read => {
            download_get(state, &query, request.method() == Method::GET).await
        }
        (Method::POST, "download", [_]) => download_post(state, request).await,
        _ => problem(StatusCode::NOT_FOUND, "API route not found"),
    }
}

async fn read_json<T: DeserializeOwned>(request: Request) -> Result<T, Response> {
    let invalid = || problem(StatusCode::BAD_REQUEST, "Invalid request body");
    if media_type(&request) != Some("application/json") {
        return Err(invalid());
    }
    json_body(&read_body(request, 128 * 1024).await?).map_err(|_| invalid())
}

async fn download_get(state: Arc<Server>, query: &Query<'_>, accepts_ticket: bool) -> Response {
    let mut selection = DownloadRequest::default();
    if accepts_ticket {
        match query.get("ticket") {
            Some(Some(ticket)) if !ticket.is_empty() => selection.ticket = Some(ticket.to_string()),
            Some(None) => {
                return private_download(problem(
                    StatusCode::GONE,
                    "This download expired. Select Download again.",
                ));
            }
            _ => {}
        }
    }
    if selection.ticket.is_none() {
        let Some(Some(path)) = query.get("path") else {
            return problem(StatusCode::BAD_REQUEST, "Invalid download selection");
        };
        selection.paths = Some(vec![path.to_string()]);
    }
    let ticketed = selection.ticket.is_some();
    let response = super::download_files(state, selection, None).await;
    if ticketed {
        private_download(response)
    } else {
        response
    }
}

async fn download_post(state: Arc<Server>, request: Request) -> Response {
    let invalid = || problem(StatusCode::BAD_REQUEST, "Invalid download selection");
    let mut selection = DownloadRequest::default();
    let paths = match media_type(&request) {
        Some("application/json") => {
            let input: Value = match read_json(request).await {
                Ok(input) => input,
                Err(response) => return response,
            };
            selection.validate_only = input["validateOnly"].as_bool().unwrap_or(false);
            selection.create_ticket =
                selection.validate_only && input["createTicket"].as_bool().unwrap_or(false);
            match input["paths"].as_str() {
                Some(encoded) => serde_json::from_str(encoded),
                None => serde_json::from_value(input["paths"].clone()),
            }
        }
        Some("application/x-www-form-urlencoded") => {
            let content = match read_body(request, 128 * 1024).await {
                Ok(content) => content,
                Err(response) => return response,
            };
            let mut values = url::form_urlencoded::parse(&content)
                .filter_map(|(key, value)| (key == "paths").then_some(value));
            let Some(value) = values.next() else {
                return invalid();
            };
            if values.next().is_some() {
                return invalid();
            }
            serde_json::from_str(&value)
        }
        _ => return invalid(),
    };
    let Ok(paths) = paths else { return invalid() };
    selection.paths = Some(paths);
    let private = selection.create_ticket;
    let lease = match super::acquire_http_lease(&state).await {
        Ok(lease) => lease,
        Err(response) => return response,
    };
    let response = super::download_files(state, selection, lease).await;
    if private {
        private_download(response)
    } else {
        response
    }
}

fn private_download(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
