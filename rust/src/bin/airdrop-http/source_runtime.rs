use std::future::IntoFuture as _;
use std::io;
use std::net::Ipv4Addr;
use std::path::Path;
use std::pin::pin;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use airdrop_workspace::{config::Settings, gateway::Gateway};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use rustix::process::{Pid, Signal, kill_process};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use super::{Server, parent_shutdown, public_request, stop_watcher, wait_for_parent};

const STARTUP_WAIT: Duration = Duration::from_secs(5);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

pub async fn serve(
    listener: TcpListener,
    state: Arc<Server>,
    settings: &Settings,
    with_dufs: bool,
    parent_pipe: bool,
    watcher: Option<JoinHandle<()>>,
) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let file_port = settings
        .text("AIRDROP_FILE_PORT")
        .as_deref()
        .unwrap_or("5000")
        .parse()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if file_port == 0 || file_port == port {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The file server port must be nonzero and differ from the Rust listener port",
        ));
    }
    let proxy = Gateway::new(file_port);
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let parent = if parent_pipe {
        Some(parent_shutdown()?)
    } else {
        None
    };
    let mut signal = pin!(async {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = wait_for_parent(parent) => {}
        }
    });

    let mut dufs = if with_dufs {
        let binary = settings
            .path("AIRDROP_DUFS_BIN")
            .unwrap_or_else(|| "dufs".into());
        let mut child = start_dufs(&binary, &state.workspace_path, file_port).await?;
        let ready = tokio::select! {
            biased;
            _ = &mut signal => None,
            result = wait_until_ready(&mut child, &proxy) => Some(result),
        };
        match ready {
            Some(Ok(())) => Some(child),
            Some(Err(error)) => {
                let _ = stop_dufs(&mut child).await;
                return Err(error);
            }
            None => {
                stop_watcher(watcher).await;
                stop_dufs(&mut child).await?;
                return Ok(());
            }
        }
    } else {
        None
    };

    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    let router = Router::new()
        .fallback(public_request)
        .with_state((state, Arc::new(proxy)));
    let mut server = pin!(
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
                stop_watcher(watcher).await;
            })
            .into_future()
    );
    println!("Airdrop API listening on localhost:{port}");

    enum Stop {
        Requested,
        FileServer(io::Result<ExitStatus>),
        Gateway(io::Result<()>),
    }
    let stop = tokio::select! {
        biased;
        _ = &mut signal => Stop::Requested,
        status = wait_for_dufs(&mut dufs) => Stop::FileServer(status),
        result = &mut server => Stop::Gateway(result),
    };
    let result = match stop {
        Stop::Gateway(result) => result,
        other => {
            let _ = shutdown.send(());
            let drained = if with_dufs {
                timeout(SHUTDOWN_WAIT, &mut server)
                    .await
                    .map_err(|_| io::Error::other("HTTP gateway shutdown timed out"))
                    .and_then(|result| result)
            } else {
                server.await
            };
            match other {
                Stop::Requested => drained,
                Stop::FileServer(Ok(status)) => Err(io::Error::other(format!(
                    "dufs stopped unexpectedly ({})",
                    status
                ))),
                Stop::FileServer(Err(error)) => Err(error),
                Stop::Gateway(_) => unreachable!("gateway was handled above"),
            }
        }
    };
    if let Some(mut child) = dufs {
        let stopped = stop_dufs(&mut child).await;
        return result.and(stopped);
    }
    result
}

async fn start_dufs(binary: &Path, directory: &Path, port: u16) -> io::Result<Child> {
    let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AddrInUse {
                return io::Error::new(error.kind(), format!("Port {port} is already in use"));
            }
            error
        })?;
    drop(reservation);
    Command::new(binary)
        .arg(directory)
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--allow-upload",
            "--allow-delete",
            "--allow-search",
            "--allow-archive",
            "--render-try-index",
            "--hidden",
            ".airdrop-*",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // Keep terminal interrupts with the supervisor so accepted transfers can drain.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("Could not start dufs: {error}")))
}

async fn wait_until_ready(child: &mut Child, proxy: &Gateway) -> io::Result<()> {
    let deadline = Instant::now() + STARTUP_WAIT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "dufs stopped during startup ({status})"
            )));
        }
        let request = Request::new(Body::empty());
        if timeout(Duration::from_millis(300), proxy.forward(request))
            .await
            .is_ok_and(|result| result.is_ok_and(|response| response.status().is_success()))
            && child.try_wait()?.is_none()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "dufs did not become ready",
            ));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_dufs(child: &mut Option<Child>) -> io::Result<ExitStatus> {
    match child {
        Some(child) => child.wait().await,
        None => std::future::pending().await,
    }
}

async fn stop_dufs(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    let Some(pid) = child.id().and_then(|pid| Pid::from_raw(pid as i32)) else {
        return Ok(());
    };
    match kill_process(pid, Signal::TERM) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        Err(error) => return Err(error.into()),
    }
    match timeout(SHUTDOWN_WAIT, child.wait()).await {
        Ok(result) => {
            result?;
        }
        Err(_) => child.kill().await?,
    }
    Ok(())
}
