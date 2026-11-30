use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use airdrop_workspace::demo::tailnet_origin;
use serde::Deserialize;
use serde_json::json;
use url::Url;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Event {
    pub state: String,
    pub message: String,
    #[serde(rename = "authURL")]
    auth_url: String,
    origin: String,
    ready: bool,
}

impl Event {
    pub fn login_url(&self) -> Option<Url> {
        let url = https(&self.auth_url)?;
        (url.host_str() == Some("login.tailscale.com")).then_some(url)
    }

    pub fn share_url(&self, path: &str) -> Option<Url> {
        let url = Url::parse(&self.origin).ok()?;
        if !self.ready
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || tailnet_origin(url.host_str()?).as_deref()
                != Some(&url.origin().ascii_serialization())
        {
            return None;
        }
        url.join(path).ok()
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
    events: Receiver<Event>,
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
        let (tx, events) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            let input = BufReader::new(stdout);
            for line in input.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str(&line)
                    && tx.send(event).is_err()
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
        Ok((
            self.events.try_iter().last(),
            self.child.try_wait()?.is_some(),
        ))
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
        assert_eq!(
            event.share_url("/secret/").unwrap().as_str(),
            "https://host.example.ts.net/secret/"
        );
        event.ready = false;
        assert!(event.share_url("/secret/").is_none());
        event.ready = true;
        event.origin = "http://100.64.0.30".into();
        assert!(event.share_url("/secret/").is_some());
        event.origin = "http://192.168.1.30".into();
        assert!(event.share_url("/secret/").is_none());
    }
}
