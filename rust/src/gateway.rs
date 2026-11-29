use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{
    HeaderMap, Uri, header,
    uri::{Authority, PathAndQuery},
};
use axum::response::Response;
use hyper_util::client::legacy::{Client, Error, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;

pub struct Gateway {
    client: Client<HttpConnector, Body>,
    files: Authority,
}

impl Gateway {
    pub fn new(file_port: u16) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(3)));
        let authority = |port| {
            format!("127.0.0.1:{port}")
                .parse()
                .expect("valid loopback authority")
        };
        Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            files: authority(file_port),
        }
    }

    pub async fn forward(&self, mut request: Request) -> Result<Response, Error> {
        let uri = Uri::builder()
            .scheme("http")
            .authority(self.files.clone())
            .path_and_query(
                request
                    .uri()
                    .path_and_query()
                    .cloned()
                    .unwrap_or_else(|| PathAndQuery::from_static("/")),
            )
            .build()
            .expect("fixed HTTP authority and parsed path");
        *request.uri_mut() = uri;
        strip_hop_by_hop(request.headers_mut());
        request.headers_mut().remove(header::HOST);
        let mut response = self.client.request(request).await?;
        strip_hop_by_hop(response.headers_mut());
        Ok(response.map(Body::new))
    }
}

pub(crate) fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let connection_headers: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| header::HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in connection_headers {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        header::HeaderName::from_static("keep-alive"),
        header::HeaderName::from_static("proxy-connection"),
    ] {
        headers.remove(name);
    }
}
