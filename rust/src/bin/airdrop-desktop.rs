#[path = "airdrop-desktop/classic.rs"]
mod classic;
#[path = "airdrop-desktop/connection.rs"]
mod connection;
#[path = "airdrop-desktop/updates.rs"]
mod updates;

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use airdrop_workspace::{Entry, Workspace, demo::Server, sort_entries};
use connection::{Connection, Event, SystemTailscale, watch_system_tailscale};
use eframe::egui::{self, Color32, RichText};
use serde::{Deserialize, Serialize};

const APP_ID: &str = "io.github.fluffydisk.AirdropRust";
const ACCENT: Color32 = Color32::from_rgb(212, 192, 255);
const MUTED: Color32 = Color32::from_rgb(178, 171, 193);
const PANEL: Color32 = Color32::from_rgb(35, 31, 45);

#[derive(Deserialize, Serialize)]
struct Preferences {
    onboarded: bool,
    reconnect: bool,
    node: String,
    #[serde(default)]
    theme: Option<String>,
}

struct Desktop {
    runtime: tokio::runtime::Runtime,
    _instance: File,
    root: PathBuf,
    folder: PathBuf,
    store: Arc<Workspace>,
    helper: PathBuf,
    origin: String,
    path: String,
    token: String,
    preferences: Preferences,
    connection: Option<Connection>,
    event: Event,
    system_tailscale: tokio::sync::watch::Receiver<SystemTailscale>,
    files: Vec<Entry>,
    clipboard: String,
    clipboard_saved: String,
    clipboard_revision: u64,
    notice: String,
    refresh_at: Instant,
    snapshot: Option<mpsc::Receiver<Snapshot>>,
    jobs: mpsc::Sender<String>,
    results: mpsc::Receiver<String>,
    update: Option<tokio::sync::watch::Receiver<updates::Update>>,
}

struct Snapshot {
    files: Option<Vec<Entry>>,
    clipboard: Option<String>,
    clipboard_revision: u64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let root = match args.next() {
        Some(flag) if flag == "--help" && args.len() == 0 => {
            println!("Usage: airdrop-desktop [--data-dir DIRECTORY]");
            return Ok(());
        }
        Some(flag) if flag == "--version" && args.len() == 0 => {
            println!("airdrop-desktop {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(flag) if flag == "--data-dir" && args.len() == 1 => {
            PathBuf::from(args.next().unwrap())
        }
        None => data_root()?,
        _ => return Err("Usage: airdrop-desktop [--data-dir DIRECTORY]".into()),
    };
    let app = Desktop::new(root)?;
    let shell = std::env::current_exe()?.with_file_name("classic");
    if shell.join("electron").is_file() {
        return classic::run(app, &shell);
    }
    let options = eframe::NativeOptions {
        // EGL swap with vsync can wait for a frame callback on a hidden surface.
        // Repaint scheduling below limits idle rendering without that wait.
        vsync: false,
        viewport: egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_inner_size([830.0, 660.0])
            .with_min_inner_size([560.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Airdrop Linux",
        options,
        Box::new(|context| {
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = Color32::from_rgb(24, 21, 31);
            visuals.widgets.inactive.bg_fill = Color32::from_rgb(55, 47, 68);
            visuals.selection.bg_fill = Color32::from_rgb(100, 79, 140);
            context.egui_ctx.set_visuals(visuals);
            context.egui_ctx.style_mut(|style| {
                style.spacing.item_spacing = egui::vec2(10.0, 10.0);
                style.spacing.button_padding = egui::vec2(11.0, 7.0);
            });
            Ok(Box::new(app))
        }),
    )?;
    Ok(())
}

fn data_root() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))
        .ok_or_else(|| io::Error::other("Could not find the user data directory"))?;
    Ok(base.join(if updates::is_flatpak() {
        "airdrop"
    } else {
        "airdrop-linux-rust"
    }))
}

impl Desktop {
    fn new(root: PathBuf) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join("workspace.lock"))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| io::Error::other("Airdrop is already open for this workspace"))?;
        let preferences = match File::open(root.join("preferences.json")) {
            Ok(file) => serde_json::from_reader(file)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Preferences {
                onboarded: false,
                reconnect: false,
                theme: None,
                node: format!(
                    "airdrop-{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..12]
                ),
            },
            Err(error) => return Err(error),
        };
        let folder = root.join("files");
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let runtime = tokio::runtime::Runtime::new()?;
        let server = runtime.block_on(Server::bind(
            &folder,
            "127.0.0.1:0".parse().unwrap(),
            Some(token.clone()),
        ))?;
        let origin = server.origin.clone();
        let path = server.path.clone();
        runtime.spawn(server.serve(std::future::pending()));
        let store = Arc::new(Workspace::open(&folder)?);
        let helper = std::env::var_os("AIRDROP_TSNET_HELPER")
            .map(PathBuf::from)
            .unwrap_or(std::env::current_exe()?.with_file_name("airdrop-tsnet"));
        let (jobs, results) = mpsc::channel();
        let (system_updates, system_tailscale) =
            tokio::sync::watch::channel(SystemTailscale::Inactive);
        runtime.spawn(watch_system_tailscale(system_updates));
        let mut app = Self {
            runtime,
            _instance: lock,
            root,
            folder,
            store,
            helper,
            origin,
            path,
            token,
            preferences,
            connection: None,
            event: Event::default(),
            system_tailscale,
            files: Vec::new(),
            clipboard: String::new(),
            clipboard_saved: String::new(),
            clipboard_revision: 0,
            notice: String::new(),
            refresh_at: Instant::now(),
            snapshot: None,
            jobs,
            results,
            update: None,
        };
        if app.preferences.reconnect {
            app.connect();
        }
        Ok(app)
    }

    fn save_preferences(&mut self) {
        let result = (|| -> io::Result<()> {
            let mut temporary = tempfile::NamedTempFile::new_in(&self.root)?;
            serde_json::to_writer(&mut temporary, &self.preferences)?;
            temporary.as_file().sync_all()?;
            temporary
                .persist(self.root.join("preferences.json"))
                .map_err(|error| error.error)?;
            Ok(())
        })();
        if let Err(error) = result {
            self.notice = format!("Could not save preferences. {error}");
        }
    }

    fn update_flatpak(&mut self) {
        if !updates::is_flatpak()
            || self
                .update
                .as_ref()
                .is_some_and(|update| update.borrow().running())
        {
            return;
        }
        let (sender, receiver) = tokio::sync::watch::channel(updates::Update::Checking);
        self.update = Some(receiver);
        self.runtime.spawn(updates::install(sender));
    }

    fn connect(&mut self) {
        if self.connection.is_some() {
            return;
        }
        self.preferences.reconnect = true;
        self.save_preferences();
        self.event = Event::default();
        match Connection::start(
            &self.helper,
            &self.root.join("tailscale"),
            &self.preferences.node,
            &self.origin,
            &self.token,
        ) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.event.state = "starting".into();
                self.event.message = "Starting the bundled Tailscale connection…".into();
            }
            Err(error) => {
                self.event.state = "error".into();
                self.event.message =
                    format!("Could not start the bundled Tailscale connection. {error}");
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(connection) = &mut self.connection {
            connection.disconnect();
        }
        self.preferences.reconnect = false;
        self.save_preferences();
        self.event = Event::default();
    }

    fn poll(&mut self) {
        if let Some(connection) = &mut self.connection {
            let stopping = connection.stopping();
            match connection.poll() {
                Ok((event, false)) if !stopping => {
                    if let Some(event) = event {
                        self.event = event;
                    }
                }
                Ok((event, true)) => {
                    self.connection = None;
                    self.event = event
                        .filter(|event| event.state == "error" && !stopping)
                        .unwrap_or_default();
                    if !stopping && self.event.message.is_empty() {
                        self.event.state = "error".into();
                        self.event.message =
                            "Tailscale stopped. Select Connect Tailscale to retry.".into();
                    }
                }
                Err(error) => {
                    self.connection = None;
                    self.event = Event::default();
                    self.event.message = format!("Could not check the Tailscale process. {error}");
                }
                _ => {}
            }
        }
        if let Some(result) = self.results.try_iter().last() {
            self.notice = result;
        }
        if !self.preferences.onboarded && self.event.share_url(&self.path).is_some() {
            self.preferences.onboarded = true;
            self.save_preferences();
        }
    }

    fn refresh_workspace(&mut self, foreground: bool) {
        if let Some(result) = self.snapshot.as_ref().map(mpsc::Receiver::try_recv) {
            match result {
                Ok(snapshot) => {
                    self.snapshot = None;
                    if let Some(files) = snapshot.files {
                        self.files = files;
                    }
                    if self.clipboard_revision == snapshot.clipboard_revision
                        && self.clipboard == self.clipboard_saved
                        && let Some(text) = snapshot.clipboard
                    {
                        self.clipboard = text.clone();
                        self.clipboard_saved = text;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.snapshot = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if foreground && self.snapshot.is_none() && self.refresh_at <= Instant::now() {
            self.refresh_at = Instant::now() + Duration::from_secs(1);
            let (sender, receiver) = mpsc::channel();
            self.snapshot = Some(receiver);
            let store = self.store.clone();
            let clipboard_revision = self.clipboard_revision;
            self.runtime.spawn_blocking(move || {
                let files = store.list("").ok().map(|mut files| {
                    files.retain(|file| file.kind == "file");
                    sort_entries(&mut files);
                    files
                });
                let clipboard = match store.read_clipboard() {
                    Ok(bytes) => String::from_utf8(bytes).ok(),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Some(String::new()),
                    Err(_) => None,
                };
                let _ = sender.send(Snapshot {
                    files,
                    clipboard,
                    clipboard_revision,
                });
            });
        }
    }

    fn add_files(&self, paths: Option<Vec<PathBuf>>) {
        let store = self.store.clone();
        self.background(move || {
            let paths =
                paths.or_else(|| rfd::FileDialog::new().set_title("Add files").pick_files())?;
            let mut added = 0;
            let mut failures = Vec::new();
            for path in paths {
                match store.send_file_with_status(&path) {
                    Ok((_, false)) => added += 1,
                    Ok((_, true)) => {}
                    Err(error) => failures.push(format!(
                        "{}: {error}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    )),
                }
            }
            if failures.is_empty() {
                Some(format!("{added} file(s) added."))
            } else {
                Some(format!("{added} file(s) added. {}", failures.join(", ")))
            }
        });
    }

    fn save_file(&self, name: String) {
        let store = self.store.clone();
        self.background(move || {
            let path = rfd::FileDialog::new().set_file_name(&name).save_file()?;
            let result = (|| -> io::Result<()> {
                let mut source = store.open_file(&name)?;
                let parent = path
                    .parent()
                    .ok_or_else(|| io::Error::other("Choose a destination folder"))?;
                let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
                io::copy(&mut source, &mut temporary)?;
                temporary.as_file().sync_all()?;
                temporary.persist(&path).map_err(|error| error.error)?;
                Ok(())
            })();
            Some(match result {
                Ok(()) => format!("Saved {name}."),
                Err(error) => format!("Could not save {name}. {error}"),
            })
        });
    }

    fn background(&self, work: impl FnOnce() -> Option<String> + Send + 'static) {
        let results = self.jobs.clone();
        std::thread::spawn(move || {
            if let Some(result) = work() {
                let _ = results.send(result);
            }
        });
    }

    fn open(&mut self, target: impl AsRef<std::ffi::OsStr>) {
        match Command::new("xdg-open").arg(target).spawn() {
            Ok(mut browser) => {
                std::thread::spawn(move || {
                    let _ = browser.wait();
                });
            }
            Err(error) => self.notice = format!("Could not open the link or folder. {error}"),
        }
    }

    fn connection_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Tailscale");
        let system_status = *self.system_tailscale.borrow();
        if system_status != SystemTailscale::Inactive {
            let note = match system_status {
                SystemTailscale::Running => {
                    "System Tailscale is already connected. Its routes or DNS settings may interfere with Airdrop. If the link fails, try disconnecting the system connection temporarily."
                }
                _ => {
                    "System Tailscale was detected. If Airdrop cannot connect, check whether the system connection is active."
                }
            };
            ui.label(RichText::new(note).color(Color32::from_rgb(245, 201, 121)));
        }
        if let Some(link) = self.event.share_url(&self.path) {
            ui.label(RichText::new("Tailnet link ready").color(Color32::from_rgb(151, 221, 178)));
            ui.label("Local check passed. The receiving device still needs access to this Airdrop node on the tailnet.");
            ui.horizontal_wrapped(|ui| {
                if primary(ui, "Copy workspace link").clicked() {
                    ui.ctx().copy_text(link.as_str().to_owned());
                    self.notice = "Workspace link copied.".into();
                }
                if let Some(direct) = self
                    .event
                    .direct_url(&self.path)
                    .filter(|direct| direct != &link)
                    && ui.button("Copy direct IP link").clicked()
                {
                    ui.ctx().copy_text(direct.as_str().to_owned());
                    self.notice = "Direct IP link copied.".into();
                }
                if ui.button("Open local workspace").clicked() {
                    self.open(format!("{}{}", self.origin, self.path));
                }
                if ui.button("Disconnect").clicked() {
                    self.disconnect();
                }
            });
        } else {
            if !self.event.message.is_empty() {
                ui.label(&self.event.message);
            }
            ui.horizontal_wrapped(|ui| {
                if let Some(auth) = self.event.login_url() {
                    if primary(ui, "Open Tailscale sign-in").clicked() {
                        self.open(auth.as_str());
                    }
                    if ui.button("Copy sign-in link").clicked() {
                        ui.ctx().copy_text(auth.as_str().to_owned());
                    }
                }
                if matches!(
                    self.event.state.as_str(),
                    "needs-https" | "https-unavailable"
                ) && ui.button("Open tailnet DNS settings").clicked()
                {
                    self.open("https://login.tailscale.com/admin/dns");
                }
                if let Some(connection) = &self.connection {
                    if ui
                        .add_enabled(!connection.stopping(), egui::Button::new("Disconnect"))
                        .clicked()
                    {
                        self.disconnect();
                    }
                } else if primary(ui, "Connect Tailscale").clicked() {
                    self.connect();
                }
            });
        }
    }
}

impl eframe::App for Desktop {
    fn update(&mut self, context: &egui::Context, _: &mut eframe::Frame) {
        self.poll();
        let foreground =
            context.input(|input| input.focused && input.viewport().minimized != Some(true));
        self.refresh_workspace(foreground);
        if foreground || self.connection.as_ref().is_some_and(Connection::stopping) {
            context.request_repaint_after(Duration::from_millis(250));
        }
        let dropped: Vec<_> = context.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            self.add_files(Some(dropped));
        }
        egui::CentralPanel::default().show(context, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(12.0);
                ui.label(RichText::new("AIRDROP LINUX").size(14.0).strong().color(ACCENT));
                ui.label(RichText::new("Shared workspace").size(34.0).strong());
                if !self.notice.is_empty() { ui.label(egui::RichText::new(&self.notice).color(ACCENT)); }
                card(ui, |ui| {
                    if !self.preferences.onboarded {
                        ui.label("Connect to your tailnet to share files and the clipboard with your devices.");
                    }
                    self.connection_panel(ui);
                    if !self.preferences.onboarded && ui.button("Use local workspace").clicked() {
                        self.preferences.onboarded = true;
                        self.save_preferences();
                    }
                });
                if !self.preferences.onboarded { return; }
                card(ui, |ui| {
                    ui.heading("Files");
                    ui.horizontal_wrapped(|ui| {
                        if primary(ui, "Add files").clicked() { self.add_files(None); }
                        if ui.button("Open folder").clicked() { self.open(self.folder.clone()); }
                        if ui.button("Open in browser").clicked() { self.open(format!("{}{}", self.origin, self.path)); }
                    });
                    if self.files.is_empty() { ui.label(RichText::new("Drop a file here or choose Add files.").color(MUTED)); }
                    for file in &self.files {
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.label(&file.name);
                            ui.label(RichText::new(format!("{} bytes", file.size)).color(MUTED));
                            if ui.button("Save a copy").clicked() { self.save_file(file.name.clone()); }
                        });
                    }
                });
                card(ui, |ui| {
                    ui.heading("Shared clipboard");
                    ui.add(egui::TextEdit::multiline(&mut self.clipboard).desired_width(f32::INFINITY).desired_rows(4));
                    ui.horizontal_wrapped(|ui| {
                        if primary(ui, "Save clipboard").clicked() {
                            self.notice = match self.store.replace_clipboard(self.clipboard.as_bytes()) {
                                Ok(()) => {
                                    self.clipboard_revision = self.clipboard_revision.wrapping_add(1);
                                    self.clipboard_saved = self.clipboard.clone();
                                    "Clipboard saved.".into()
                                }
                                Err(error) => format!("Could not save the clipboard. {error}"),
                            };
                        }
                        if ui.button("Copy text").clicked() { context.copy_text(self.clipboard.clone()); }
                    });
                });
            });
        });
    }
}

fn primary(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .strong()
                .color(Color32::from_rgb(34, 24, 52)),
        )
        .fill(ACCENT),
    )
}

fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL)
        .corner_radius(12)
        .inner_margin(16)
        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(66, 56, 82)))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            content(ui);
        });
}
