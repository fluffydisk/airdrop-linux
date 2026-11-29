use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{MissedTickBehavior, interval};

use crate::{Workspace, push, snapshot, subscriptions};

const SCAN_INTERVAL: Duration = Duration::from_millis(800);
const STABLE_FOR: Duration = Duration::from_millis(1600);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Notification {
    title: &'static str,
    body: String,
    file_name: String,
    size: u64,
}

struct Tracker {
    seen: BTreeMap<String, snapshot::FileSignature>,
    pending: BTreeMap<String, (snapshot::FileSignature, Instant)>,
    state: Workspace,
    dirty: bool,
}

impl Tracker {
    fn save(&self) -> io::Result<()> {
        let dir = self.state.descriptor_path();
        let mut temp = tempfile::Builder::new()
            .prefix(".seen-files-")
            .tempfile_in(&dir)?;
        serde_json::to_writer_pretty(&mut temp, &self.seen)?;
        temp.persist(dir.join("seen-files.json"))
            .map_err(|error| error.error)?;
        Ok(())
    }

    fn update(&mut self, workspace: &Workspace, now: Instant) -> io::Result<Vec<Notification>> {
        let current = snapshot::scan(workspace)?;
        let count = self.seen.len();
        self.seen.retain(|name, _| current.contains_key(name));
        self.dirty |= count != self.seen.len();
        self.pending.retain(|name, _| current.contains_key(name));

        let mut notifications = Vec::new();
        for (name, signature) in current {
            if self.seen.get(&name) == Some(&signature) {
                self.pending.remove(&name);
                continue;
            }
            let candidate = self
                .pending
                .entry(name.clone())
                .or_insert_with(|| (signature.clone(), now));
            if candidate.0 != signature {
                *candidate = (signature, now);
                continue;
            }
            if now.duration_since(candidate.1) >= STABLE_FOR {
                self.pending.remove(&name);
                notifications.push(Notification {
                    title: "New file received",
                    body: name.clone(),
                    file_name: name.clone(),
                    size: signature.size,
                });
                self.seen.insert(name, signature);
                self.dirty = true;
            }
        }
        if self.dirty {
            match self.save() {
                Ok(()) => self.dirty = false,
                Err(error) => eprintln!("Could not save file notification state: {error}"),
            }
        }
        Ok(notifications)
    }
}

pub fn start(
    directory: PathBuf,
    workspace: Arc<Workspace>,
    state: Workspace,
    store: Arc<Mutex<subscriptions::Store>>,
    sender: push::Sender,
) -> io::Result<JoinHandle<()>> {
    let identity = workspace.directory_identity()?;
    // Baseline before serving requests so startup never announces existing files.
    let tracker = Tracker {
        seen: snapshot::scan(&workspace)?,
        pending: BTreeMap::new(),
        state,
        dirty: false,
    };
    tracker.save()?;

    let (batches, mut incoming) = mpsc::channel::<Vec<Notification>>(8);
    let scan = async move {
        let mut tracker = tracker;
        let mut clock = interval(SCAN_INTERVAL);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        clock.tick().await;
        loop {
            clock.tick().await;
            let Ok(slot) = batches.reserve().await else {
                return;
            };
            let workspace = Arc::clone(&workspace);
            let directory = directory.clone();
            let identity = identity.clone();
            let scan = spawn_blocking(move || {
                let result = Workspace::open(&directory)
                    .and_then(|dir| dir.directory_identity())
                    .and_then(|current| {
                        if current != identity {
                            return Err(io::Error::other("share directory changed"));
                        }
                        tracker.update(&workspace, Instant::now())
                    });
                (tracker, result)
            })
            .await;
            let Ok((updated, result)) = scan else {
                eprintln!("File notification scan stopped unexpectedly");
                return;
            };
            tracker = updated;
            match result {
                Ok(batch) if !batch.is_empty() => slot.send(batch),
                Ok(_) => {}
                Err(error) => eprintln!("File notification scan failed: {error}"),
            }
        }
    };

    let dispatch = async move {
        while let Some(batch) = incoming.recv().await {
            for notification in batch {
                let payload = serde_json::to_vec(&notification).expect("serializable notification");
                let store_for_read = Arc::clone(&store);
                let subscriptions = spawn_blocking(move || {
                    store_for_read
                        .lock()
                        .map(|store| store.list().to_vec())
                        .ok()
                })
                .await;
                let Ok(Some(subscriptions)) = subscriptions else {
                    eprintln!("Could not read push subscriptions");
                    continue;
                };
                for subscription in subscriptions {
                    match sender.send(subscription.value, &payload).await {
                        push::Delivery::Delivered => {}
                        push::Delivery::NotFound | push::Delivery::Gone => {
                            let store = Arc::clone(&store);
                            let expiry = spawn_blocking(move || {
                                store
                                    .lock()
                                    .map_err(|_| io::Error::other("subscription lock poisoned"))?
                                    .expire(subscription.generation)
                            })
                            .await;
                            if !matches!(expiry, Ok(Ok(()))) {
                                eprintln!("Could not remove an expired push subscription");
                            }
                        }
                        push::Delivery::Failed => eprintln!("Temporary push delivery failure"),
                        push::Delivery::TimedOut => eprintln!("Push delivery timed out"),
                    }
                }
            }
        }
    };

    Ok(tokio::spawn(async move {
        tokio::join!(scan, dispatch);
    }))
}
