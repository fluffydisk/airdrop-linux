use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use airdrop_workspace::demo::tailnet_origin;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;
use url::Url;

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Event {
    pub state: String,
    pub message: String,
    #[serde(rename = "authURL")]
    auth_url: String,
    origin: String,
    direct_origin: String,
    ready: bool,
}

impl Event {
    pub fn login_url(&self) -> Option<Url> {
        let url = https(&self.auth_url)?;
        (url.host_str() == Some("login.tailscale.com")).then_some(url)
    }

    pub fn share_url(&self, path: &str) -> Option<Url> {
        self.ready.then_some(())?;
        workspace_url(&self.origin, path)
    }

    pub fn direct_url(&self, path: &str) -> Option<Url> {
        self.ready.then_some(())?;
        workspace_url(&self.direct_origin, path).filter(|url| url.scheme() == "http")
    }
}

fn workspace_url(origin: &str, path: &str) -> Option<Url> {
    let url = Url::parse(origin).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || tailnet_origin(url.host_str()?).as_deref() != Some(&url.origin().ascii_serialization())
    {
        return None;
    }
    url.join(path).ok()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SystemTailscale {
    #[default]
    Inactive,
    Running,
    Detected,
}

pub async fn watch_system_tailscale(updates: tokio::sync::watch::Sender<SystemTailscale>) {
    loop {
        let socket = Path::new("/var/run/tailscale/tailscaled.sock");
        let status = tokio::time::timeout(Duration::from_secs(2), system_status(socket)).await;
        let status = match status {
            Ok(Ok(status)) => status,
            _ if socket.exists() || Path::new("/sys/class/net/tailscale0").exists() => {
                SystemTailscale::Detected
            }
            _ => SystemTailscale::Inactive,
        };
        updates.send_if_modified(|last| {
            let changed = *last != status;
            *last = status;
            changed
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn system_status(
    socket: &Path,
) -> Result<SystemTailscale, Box<dyn std::error::Error + Send + Sync>> {
    let stream = tokio::net::UnixStream::connect(socket).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let _connection = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
    let response = sender
        .send_request(
            hyper::Request::builder()
                .uri("/localapi/v0/status?peers=false")
                .header("host", "local-tailscaled.sock")
                .header("connection", "close")
                .body(Empty::<Bytes>::new())?,
        )
        .await?;
    if !response.status().is_success() {
        return Ok(SystemTailscale::Detected);
    }
    let body = Limited::new(response.into_body(), 256 * 1024)
        .collect()
        .await?
        .to_bytes();
    let status: serde_json::Value = serde_json::from_slice(&body)?;
    match status["BackendState"].as_str() {
        Some("Running") => Ok(SystemTailscale::Running),
        Some(_) => Ok(SystemTailscale::Inactive),
        None => Ok(SystemTailscale::Detected),
    }
}

fn https(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none())
    .then_some(url)
}

pub struct Connection {
    child: Child,
    events: watch::Receiver<Option<Event>>,
    deadline: Option<Instant>,
}

impl Connection {
    pub fn start(
        helper: &Path,
        state: &Path,
        node: &str,
        origin: &str,
        token: &str,
    ) -> io::Result<Self> {
        let mut child = Command::new(helper)
            .env_remove("TS_AUTHKEY")
            .env_remove("TS_AUTH_KEY")
            .arg("--state-dir")
            .arg(state)
            .arg("--hostname")
            .arg(node)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Err(error) = (|| {
            let input = child.stdin.as_mut().expect("piped input");
            serde_json::to_writer(
                &mut *input,
                &json!({"target": origin, "token": token, "workspace": true}),
            )?;
            input.write_all(b"\n")
        })() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        let stdout = child.stdout.take().expect("piped output");
        // Keep draining the helper even when a hidden window stops repainting.
        let (tx, events) = watch::channel(None);
        std::thread::spawn(move || {
            let input = BufReader::new(stdout);
            for line in input.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str(&line)
                    && tx.send(Some(event)).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            events,
            deadline: None,
        })
    }

    pub fn disconnect(&mut self) {
        self.child.stdin.take();
        self.deadline = Some(Instant::now() + Duration::from_secs(3));
    }

    pub fn poll(&mut self) -> io::Result<(Option<Event>, bool)> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            let _ = self.child.kill();
        }
        let event = match self.events.has_changed() {
            Ok(false) => None,
            _ => self.events.borrow_and_update().clone(),
        };
        Ok((event, self.child.try_wait()?.is_some()))
    }

    pub fn stopping(&self) -> bool {
        self.deadline.is_some()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.child.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_only_expected_tailscale_origins() {
        let mut event = Event {
            ready: true,
            ..Event::default()
        };
        event.auth_url = "https://login.tailscale.com/a/demo".into();
        assert!(event.login_url().is_some());
        event.auth_url = "https://login.tailscale.com.invalid/a/demo".into();
        assert!(event.login_url().is_none());
        event.origin = "https://host.example.ts.net".into();
        event.direct_origin = "http://100.64.0.30".into();
        assert_eq!(
            event.share_url("/secret/").unwrap().as_str(),
            "https://host.example.ts.net/secret/"
        );
        assert_eq!(
            event.direct_url("/secret/").unwrap().as_str(),
            "http://100.64.0.30/secret/"
        );
        event.ready = false;
        assert!(event.share_url("/secret/").is_none());
        assert!(event.direct_url("/secret/").is_none());
        event.ready = true;
        event.origin = "http://100.64.0.30".into();
        assert!(event.share_url("/secret/").is_some());
        event.origin = "http://192.168.1.30".into();
        assert!(event.share_url("/secret/").is_none());
    }

    #[tokio::test]
    async fn detects_a_running_system_tailscale_through_its_local_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("tailscaled.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let received = stream.read(&mut request).await.unwrap();
            assert!(
                request[..received].starts_with(b"GET /localapi/v0/status?peers=false HTTP/1.1")
            );
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 26\r\nConnection: close\r\n\r\n{\"BackendState\":\"Running\"}").await.unwrap();
        });
        assert_eq!(
            system_status(&socket).await.unwrap(),
            SystemTailscale::Running
        );
        daemon.await.unwrap();
    }
}
