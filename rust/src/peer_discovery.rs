use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Read, Write};
use std::net::IpAddr;
use std::time::Duration;

use mdns_sd::{DaemonEvent, IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::Deserialize;
use serde_json::{Value, json};

const SERVICE_TYPE: &str = "_airdrop-linux._tcp.local.";
const SHUTDOWN_TIME: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
struct Config {
    id: String,
    name: String,
    port: u16,
    revision: String,
    interfaces: Vec<Interface>,
}

#[derive(Deserialize)]
struct Interface {
    name: String,
    address: String,
}

#[tokio::main(flavor = "current_thread")]
pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut line = Vec::new();
    io::stdin()
        .lock()
        .take(64 * 1024)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err("Invalid Nearby discovery configuration".into());
    }
    let config: Config = serde_json::from_slice(&line)?;
    if !valid_id(&config.id) || config.port == 0 {
        return Err("Invalid Nearby discovery identity or port".into());
    }
    let mut names = HashSet::new();
    let mut addresses = Vec::new();
    for interface in config.interfaces {
        if let Ok(address) = interface
            .address
            .split('%')
            .next()
            .unwrap_or_default()
            .parse::<IpAddr>()
            && !address.is_loopback()
            && !address.is_unspecified()
            && !address.is_multicast()
        {
            names.insert(interface.name);
            addresses.push(address);
        }
    }
    if addresses.is_empty() {
        return Err("No eligible Nearby network interfaces".into());
    }
    let daemon = ServiceDaemon::new()?;
    let monitor = daemon.monitor()?;
    daemon.disable_interface(IfKind::All)?;
    daemon.enable_interface(names.into_iter().map(IfKind::Name).collect::<Vec<_>>())?;
    let name = format!("Airdrop-{}", &config.id[..16]);
    let hostname = format!("airdrop-{}.local.", &config.id[..32]);
    let service = ServiceInfo::new(
        SERVICE_TYPE,
        &name,
        &hostname,
        addresses.as_slice(),
        config.port,
        &[
            ("id", config.id.as_str()),
            ("name", config.name.as_str()),
            ("v", "1"),
            ("revision", config.revision.as_str()),
        ][..],
    )?;
    let fullname = service.get_fullname().to_owned();
    daemon.register(service)?;
    let browser = daemon.browse(SERVICE_TYPE)?;
    send(json!({ "event": "ready" }))?;
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::stdin().read(&mut [0; 1]);
        let _ = stop.send(());
    });
    let mut resolved = HashMap::new();
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            event = monitor.recv_async() => {
                if let DaemonEvent::Error(error) = event? {
                    send(json!({ "event": "error", "message": error.to_string() }))?;
                }
            }
            event = browser.recv_async() => match event? {
                ServiceEvent::ServiceResolved(service) => {
                    let Some(id) = service.get_property_val_str("id") else { continue; };
                    let Some(name) = service.get_property_val_str("name") else { continue; };
                    if !valid_id(id) || id == config.id || service.get_property_val_str("v") != Some("1") {
                        continue;
                    }
                    let fullname = service.get_fullname();
                    if resolved.len() >= 256 && !resolved.contains_key(fullname) {
                        continue;
                    }
                    resolved.insert(fullname.to_owned(), id.to_owned());
                    let mut addresses: Vec<_> = service.get_addresses().iter().map(ToString::to_string).collect();
                    addresses.sort_unstable();
                    send(json!({
                        "event": "service",
                        "service": { "txt": { "id": id, "name": name, "v": "1" },
                            "port": service.get_port(), "addresses": addresses }
                    }))?;
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    if let Some(id) = resolved.remove(&fullname) {
                        send(json!({ "event": "removed", "id": id }))?;
                    }
                }
                _ => {}
            }
        }
    }
    if let Ok(result) = daemon.unregister(&fullname) {
        let _ = tokio::time::timeout(SHUTDOWN_TIME, result.recv_async()).await;
    }
    if let Ok(result) = daemon.shutdown() {
        let _ = tokio::time::timeout(SHUTDOWN_TIME, result.recv_async()).await;
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'f' | b'0'..=b'9'))
}

fn send(value: Value) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &value)?;
    writeln!(stdout)?;
    stdout.flush()
}
