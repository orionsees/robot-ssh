//! The GUI.  Everything slow (network scans, ssh) runs on worker threads that
//! write into `Shared`; the UI thread only reads it and draws.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use eframe::egui::{self, Color32, RichText, Ui};

use crate::finder::{self, KeySet, ScanResult};
use crate::fleet::{self, Fleet, PubKey, Robot};
use crate::ops::{self, Check, Fix, GitInfo, KeyEntry, Login, RobotState, Who};
use crate::settings::{self, Settings};
use crate::sshconf;
use crate::theme::{self, ACCENT, AMBER, GREEN, RED};


#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Robots,
    Setup,
    Access,
    Network,
    Fleet,
}

#[derive(Default, Clone)]
struct RobotStatus {
    checking: bool,
    state: Option<RobotState>,
    check: Option<Check>,
}

#[derive(Clone)]
enum KeysState {
    Loading,
    Loaded(Vec<KeyEntry>),
    Failed(String),
}

#[derive(Clone)]
struct Preview {
    name: String,
    ip: String,
    result: Option<Result<KeySet, String>>, // None while looking
}

/// State written by worker threads.
#[derive(Default)]
struct Shared {
    log: Vec<String>,
    tasks: BTreeMap<u64, String>,
    status: BTreeMap<String, RobotStatus>,
    local_checks: Option<Vec<Check>>,
    keys: BTreeMap<String, KeysState>,
    scan: Option<ScanResult>,
    scanning: bool,
    preview: Option<Preview>,
    git: Option<GitInfo>,
    /// Set once a newer release has been installed over this binary.
    updated: Option<String>,
    // requests to the UI thread
    reload_fleet: bool,
    refresh_status: Vec<String>,
    close_dialog: bool,
}

#[derive(Clone)]
struct Worker {
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
}

impl Worker {
    fn say(&self, msg: &str) {
        self.with(|s| s.log.extend(msg.lines().map(str::to_string)));
    }

    fn with<R>(&self, f: impl FnOnce(&mut Shared) -> R) -> R {
        let r = f(&mut self.shared.lock().unwrap());
        self.ctx.request_repaint();
        r
    }
}

struct AddForm {
    name: String,
    user: String,
    ip: String,
    /// Re-registering an existing robot (name and user fixed).
    replace: bool,
}

enum Dialog {
    Add(AddForm),
    Authorize(Vec<(String, String)>),
    EnableShutdown(Vec<(String, String)>),
    Shutdown(Vec<String>),
    Remove(String),
    Revoke { who: Who, label: String, robots: Vec<String>, mine: bool, force: bool },
    Push { message: String },
}

pub struct App {
    settings: Settings,
    fleet: Option<Fleet>,
    robots: Vec<Robot>,
    fleet_error: Option<String>,
    fleet_input: String,
    page: Page,
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
    next_task: u64,
    selected: BTreeSet<String>,
    own_key: Option<PubKey>,
    dialog: Option<Dialog>,
    grant_text: String,
    grant_targets: BTreeSet<String>,
    revoke_text: String,
    conf_text: String,
    /// This binary's path, taken before an update can replace it.
    exe: Option<PathBuf>,
    logo: Option<egui::TextureHandle>,
    log_open: bool,
    has_vscode: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, fleet_arg: Option<PathBuf>) -> Self {
        theme::apply(&cc.egui_ctx);
        let settings = Settings::load();
        let fleet = settings::find_fleet(fleet_arg, &settings);
        let mut app = App {
            fleet_input: fleet.as_ref().map(|f| f.dir.display().to_string()).unwrap_or_default(),
            settings,
            fleet: None,
            robots: vec![],
            fleet_error: None,
            page: Page::Robots,
            shared: Arc::default(),
            ctx: cc.egui_ctx.clone(),
            next_task: 0,
            selected: BTreeSet::new(),
            own_key: None,
            dialog: None,
            grant_text: String::new(),
            grant_targets: BTreeSet::new(),
            revoke_text: String::new(),
            conf_text: String::new(),
            exe: crate::update::current_exe(),
            logo: theme::logo_texture(&cc.egui_ctx),
            log_open: false,
            has_vscode: ops::which("code").is_some(),
        };
        match fleet {
            Some(f) => app.open_fleet(f),
            None => app.page = Page::Fleet,
        }
        if crate::update::auto_enabled() {
            app.check_update();
        }
        app
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    fn worker(&self) -> Worker {
        Worker { shared: self.shared.clone(), ctx: self.ctx.clone() }
    }

    fn say(&self, msg: &str) {
        self.worker().say(msg);
    }

    fn spawn(&mut self, label: &str, f: impl FnOnce(&Worker) + Send + 'static) {
        let id = self.next_task;
        self.next_task += 1;
        let w = self.worker();
        w.with(|s| s.tasks.insert(id, label.to_string()));
        std::thread::spawn(move || {
            f(&w);
            w.with(|s| s.tasks.remove(&id));
        });
    }

    /// Install a newer release over this binary if there is one.
    fn check_update(&mut self) {
        self.spawn("Checking for updates", |w| match crate::update::update(&|m| w.say(m)) {
            Ok(crate::update::Outcome::UpToDate) => {}
            Ok(crate::update::Outcome::Updated { version, .. }) => {
                w.say(&format!("✔ Updated to {version}. Restart to use it."));
                w.with(|s| s.updated = Some(version));
            }
            Err(e) => w.say(&format!("! Update check: {e}")),
        });
    }

    fn busy(&self, label: &str) -> bool {
        self.lock().tasks.values().any(|t| t == label)
    }

    // ── fleet ───────────────────────────────────────────────────────────────

    fn open_fleet(&mut self, f: Fleet) {
        self.settings.remember(&f.dir);
        self.fleet_input = f.dir.display().to_string();
        self.fleet = Some(f);
        {
            let mut s = self.lock();
            s.status.clear();
            s.keys.clear();
            s.git = None;
            s.local_checks = None;
        }
        self.selected.clear();
        self.grant_targets.clear();
        self.reload_fleet();
        self.refresh_all();
    }

    /// Re-read robots.conf and this PC's key.
    fn reload_fleet(&mut self) {
        self.own_key = ops::own_key();
        let Some(f) = &self.fleet else { return };
        match f.load() {
            Ok(r) => {
                self.robots = r;
                self.fleet_error = None;
            }
            Err(e) => {
                self.robots.clear();
                self.fleet_error = Some(e);
            }
        }
        self.conf_text = std::fs::read_to_string(f.conf()).unwrap_or_default();
        let names: BTreeSet<String> = self.robots.iter().map(|r| r.name.clone()).collect();
        self.selected.retain(|n| names.contains(n));
        self.grant_targets.retain(|n| names.contains(n));
        let mut s = self.lock();
        s.status.retain(|n, _| names.contains(n));
        s.keys.retain(|n, _| names.contains(n));
    }

    fn names(&self) -> Vec<String> {
        self.robots.iter().map(|r| r.name.clone()).collect()
    }

    fn user_of(&self, name: &str) -> String {
        self.robots.iter().find(|r| r.name == name).map(|r| r.user.clone()).unwrap_or_default()
    }

    fn refresh_all(&mut self) {
        let names = self.names();
        self.refresh_status(names);
        self.run_local_checks();
        self.refresh_git();
    }

    fn refresh_status(&mut self, names: Vec<String>) {
        if names.is_empty() {
            return;
        }
        {
            let mut s = self.lock();
            for n in &names {
                s.status.entry(n.clone()).or_default().checking = true;
            }
        }
        self.spawn("Checking robots", move |w| {
            ops::status(&names, &|m| w.say(m), &|name, state| {
                let check = ops::doctor_robot(name, &state);
                w.with(|s| {
                    s.status.insert(name.into(), RobotStatus { checking: false, state: Some(state), check: Some(check) });
                });
            });
        });
    }

    fn run_local_checks(&mut self) {
        let Some(f) = self.fleet.clone() else { return };
        self.spawn("Checking this PC", move |w| {
            let checks = ops::doctor_local(&f);
            w.with(|s| s.local_checks = Some(checks));
        });
    }

    fn refresh_git(&mut self) {
        let Some(f) = self.fleet.clone() else { return };
        self.spawn("Reading git status", move |w| {
            let info = ops::git_info(&f);
            w.with(|s| s.git = Some(info));
        });
    }

    fn install(&mut self) {
        let Some(f) = self.fleet.clone() else { return };
        self.say("── Setting up this PC");
        self.spawn("Setting up this PC", move |w| {
            let ok = ops::install(&f, &|m| w.say(m));
            let names: Vec<String> = f.load().unwrap_or_default().into_iter().map(|r| r.name).collect();
            if ok {
                w.say("Looking for the robots…");
            }
            let checks = ops::doctor_local(&f);
            w.with(|s| {
                s.local_checks = Some(checks);
                s.reload_fleet = true;
                if ok {
                    s.refresh_status = names;
                }
            });
        });
    }

    fn load_keys(&mut self, names: Vec<String>) {
        {
            let mut s = self.lock();
            for n in &names {
                s.keys.insert(n.clone(), KeysState::Loading);
            }
        }
        self.spawn("Reading authorized keys", move |w| {
            std::thread::scope(|sc| {
                for n in &names {
                    sc.spawn(move || {
                        let r = match ops::list_keys(n) {
                            Ok(k) => KeysState::Loaded(k),
                            Err(e) => KeysState::Failed(e),
                        };
                        w.with(|s| s.keys.insert(n.clone(), r));
                    });
                }
            });
        });
    }

    fn scan(&mut self) {
        self.lock().scanning = true;
        self.say("── Scanning the network for SSH hosts");
        self.spawn("Scanning the network", |w| {
            let r = finder::scan(finder::SSH_PORT);
            for n in &r.notes {
                w.say(n);
            }
            w.say(&format!("{} SSH hosts on {}", r.hosts.len(), r.nets.join(", ")));
            w.with(|s| {
                s.scan = Some(r);
                s.scanning = false;
            });
        });
    }

    // ── frame ───────────────────────────────────────────────────────────────

    fn handle_requests(&mut self) {
        let (reload, refresh, close) = {
            let mut s = self.lock();
            (
                std::mem::take(&mut s.reload_fleet),
                std::mem::take(&mut s.refresh_status),
                std::mem::take(&mut s.close_dialog),
            )
        };
        if reload {
            self.reload_fleet();
        }
        if !refresh.is_empty() {
            self.refresh_status(refresh);
        }
        if close {
            self.dialog = None;
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(t) = &self.logo {
                ui.add(egui::Image::new(egui::load::SizedTexture::new(t.id(), [30.0, 30.0])));
            }
            ui.label(RichText::new("Robot SSH").size(20.0).strong());
            ui.add_space(10.0);
            match &self.fleet {
                Some(f) => {
                    let name = f.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| f.dir.display().to_string());
                    let resp = ui
                        .add(egui::Button::new(RichText::new(format!("📁 {name}")).weak()).frame(false))
                        .on_hover_text(format!("Fleet: {}\nClick to open another fleet", f.dir.display()));
                    if resp.clicked() {
                        self.page = Page::Fleet;
                    }
                }
                None => {
                    theme::pill(ui, AMBER, "no fleet open");
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format!("v{}", crate::update::VERSION)).weak().small());
                if ui.button("⟳").on_hover_text("Re-read the fleet files and check everything again").clicked() {
                    self.reload_fleet();
                    self.refresh_all();
                }
                let updated = self.lock().updated.clone();
                if let (Some(v), Some(exe)) = (updated, &self.exe) {
                    if ui.add(theme::primary(&format!("⟳ Restart to use v{v}"))).clicked() {
                        crate::update::restart(exe);
                    }
                }
                let tasks: Vec<String> = self.lock().tasks.values().cloned().collect::<BTreeSet<_>>().into_iter().collect();
                if !tasks.is_empty() {
                    ui.label(RichText::new(tasks.join(" · ")).weak());
                    ui.spinner();
                }
            });
        });
    }

    fn nav(&mut self, ui: &mut Ui) {
        ui.add_space(10.0);
        let not_ready = self.lock().local_checks.as_ref().is_some_and(|c| c.iter().any(|c| !c.ok));
        let refused = self.lock().status.values().any(|s| s.state.as_ref().is_some_and(|st| st.login != Login::Ok));
        let font = egui::TextStyle::Body.resolve(ui.style());
        let width = ui.available_width();
        for (page, label, warn) in [
            (Page::Robots, "🖧   Robots", refused),
            (Page::Setup, "🛠   Setup", not_ready),
            (Page::Access, "🔑   Access", false),
            (Page::Network, "📡   Network", false),
            (Page::Fleet, "📁   Fleet & git", false),
        ] {
            let selected = self.page == page;
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 36.0), egui::Sense::click());
            ui.add_space(-4.0);
            let p = ui.painter();
            if selected {
                p.rect_filled(rect, 8.0, ACCENT.gamma_multiply(0.18));
                let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 8.0), egui::vec2(3.0, rect.height() - 16.0));
                p.rect_filled(bar, 2.0, ACCENT);
            } else if resp.hovered() {
                p.rect_filled(rect, 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
            }
            let color = if selected { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
            p.text(rect.left_center() + egui::vec2(14.0, 0.0), egui::Align2::LEFT_CENTER, label, font.clone(), color);
            if warn {
                p.circle_filled(rect.right_center() - egui::vec2(14.0, 0.0), 4.0, AMBER);
            }
            if resp.clicked() {
                self.page = page;
            }
        }
    }

    fn log_line(line: &str) -> RichText {
        let t = line.trim_start();
        let color = if t.starts_with('✔') {
            Some(GREEN)
        } else if t.starts_with('✖') || t.contains(" ✖ ") {
            Some(RED)
        } else if t.starts_with('!') || t.starts_with("──") {
            Some(AMBER)
        } else {
            None
        };
        let mut rt = RichText::new(line).monospace();
        if let Some(c) = color {
            rt = rt.color(c);
        }
        rt
    }

    /// The log: one line (the latest message) until opened.
    fn log_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let arrow = if self.log_open { "⏷ Log" } else { "⏵ Log" };
            if ui.add(egui::Button::new(RichText::new(arrow).strong()).frame(false)).clicked() {
                self.log_open = !self.log_open;
            }
            if self.log_open {
                if ui.small_button("Clear").clicked() {
                    self.lock().log.clear();
                }
                if ui.small_button("Copy").clicked() {
                    let text = self.lock().log.join("\n");
                    ui.ctx().copy_text(text);
                }
            } else if let Some(last) = self.last_log_line() {
                let resp = ui.add(egui::Label::new(Self::log_line(&last)).truncate().sense(egui::Sense::click()));
                if resp.on_hover_text("Show the whole log").clicked() {
                    self.log_open = true;
                }
            }
        });
    }

    fn last_log_line(&self) -> Option<String> {
        self.lock().log.iter().rev().find(|l| !l.trim().is_empty() && l.as_str() != "<shot>").cloned()
    }

    fn log_panel(&mut self, ui: &mut Ui) {
        self.log_bar(ui);
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            let log = self.lock().log.clone();
            for line in log {
                ui.label(Self::log_line(&line));
            }
        });
    }

    // ── pages ───────────────────────────────────────────────────────────────

    fn page_robots(&mut self, ui: &mut Ui) {
        let status = self.lock().status.clone();
        let robots = self.robots.clone();
        let online = robots
            .iter()
            .filter(|r| status.get(&r.name).and_then(|s| s.state.as_ref()).is_some_and(|s| s.login == Login::Ok))
            .count();
        let checking = status.values().any(|s| s.checking);
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Robots").strong());
            if !robots.is_empty() {
                if checking {
                    theme::pill(ui, ui.visuals().weak_text_color(), "checking…");
                } else {
                    let color = if online == robots.len() { GREEN } else { AMBER };
                    theme::pill(ui, color, &format!("{online} of {} reachable", robots.len()));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme::primary("➕ Add robot")).clicked() {
                    self.open_add(String::new(), String::new(), String::new(), false);
                }
                if ui.button("📡 Scan network").clicked() {
                    self.page = Page::Network;
                    self.scan();
                }
                if ui.add_enabled(!checking, egui::Button::new("⟳ Check all")).clicked() {
                    let n = self.names();
                    self.refresh_status(n);
                }
            });
        });
        if let Some(e) = &self.fleet_error {
            ui.colored_label(RED, e);
        }
        ui.add_space(6.0);

        self.setup_banner(ui);
        self.access_banner(ui);

        if robots.is_empty() {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No robots in this fleet yet").size(18.0).strong());
                ui.label(RichText::new("Add one with its name, login user and current IP.\nDon't know the IP? Scan the network.").weak());
                ui.add_space(10.0);
                if ui.add(theme::primary("➕ Add robot")).clicked() {
                    self.open_add(String::new(), String::new(), String::new(), false);
                }
                if ui.button("📡 Scan network").clicked() {
                    self.page = Page::Network;
                    self.scan();
                }
            });
            return;
        }

        self.selection_bar(ui, &robots);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let gap = 12.0;
            let avail = ui.available_width() - 2.0;
            let cols = ((avail + gap) / (330.0 + gap)).floor().max(1.0) as usize;
            let card_w = (avail - gap * (cols as f32 - 1.0)) / cols as f32;
            for row in robots.chunks(cols) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for r in row {
                        let st = status.get(&r.name).cloned().unwrap_or_default();
                        self.robot_card(ui, r, &st, card_w);
                    }
                });
                ui.add_space(gap - ui.spacing().item_spacing.y);
            }
        });
    }

    /// Actions on the selected robots; shown only while some are selected.
    fn selection_bar(&mut self, ui: &mut Ui, robots: &[Robot]) {
        let sel: Vec<String> = robots.iter().map(|r| r.name.clone()).filter(|n| self.selected.contains(n)).collect();
        if sel.is_empty() {
            return;
        }
        theme::banner(ACCENT).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{} selected", sel.len())).strong());
                ui.add_space(6.0);
                if ui.button("⟳ Check").clicked() {
                    self.refresh_status(sel.clone());
                }
                if ui.button("🔑 Authorize…").on_hover_text("Copy this PC's key to them, using their passwords").clicked() {
                    self.dialog = Some(Dialog::Authorize(sel.iter().map(|n| (n.clone(), String::new())).collect()));
                }
                if ui.button("Enable shutdown…").on_hover_text("Once per robot: allow power-off without a sudo password").clicked() {
                    self.dialog = Some(Dialog::EnableShutdown(sel.iter().map(|n| (n.clone(), String::new())).collect()));
                }
                if ui.button(RichText::new("🔌 Shut down…").color(RED)).clicked() {
                    self.dialog = Some(Dialog::Shutdown(sel.clone()));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Select all").clicked() {
                        self.selected = robots.iter().map(|r| r.name.clone()).collect();
                    }
                    if ui.button("Clear").clicked() {
                        self.selected.clear();
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    fn status_text(st: &RobotStatus) -> (Color32, String) {
        match &st.state {
            None if st.checking => (Color32::GRAY, "Checking…".into()),
            None => (Color32::GRAY, "Not checked".into()),
            Some(s) => match &s.login {
                Login::Ok => (GREEN, "Online".into()),
                Login::NotFound => (AMBER, "Not found on the network".into()),
                Login::KeyRefused => (RED, "This PC's key is not accepted".into()),
                Login::HostKeyMismatch => (RED, "Host key changed".into()),
                Login::Other(e) => {
                    let mut c = e.chars();
                    (RED, c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default())
                }
            },
        }
    }

    fn robot_card(&mut self, ui: &mut Ui, r: &Robot, st: &RobotStatus, width: f32) {
        let selected = self.selected.contains(&r.name);
        let ok = st.state.as_ref().is_some_and(|s| s.login == Login::Ok);
        let (color, text) = Self::status_text(st);
        let stroke_w = if selected { 1.5 } else { 1.0 };
        let mut frame = theme::card(ui);
        if selected {
            frame = frame.stroke(egui::Stroke::new(stroke_w, ACCENT));
        }
        frame.show(ui, |ui| {
            ui.set_width(width - 28.0 - 2.0 * stroke_w);
            ui.set_min_height(118.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    let mut sel = selected;
                    if ui.checkbox(&mut sel, "").on_hover_text("Select, to act on several robots at once").changed() {
                        if sel {
                            self.selected.insert(r.name.clone());
                        } else {
                            self.selected.remove(&r.name);
                        }
                    }
                    theme::dot(ui, color);
                    ui.label(RichText::new(&r.name).size(18.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.robot_menu(ui, r, st);
                    });
                });
                let ip = st.state.as_ref().and_then(|s| s.ip.clone()).unwrap_or_else(|| "–".into());
                ui.label(RichText::new(format!("{}@{ip}", r.user)).monospace().weak());
                ui.horizontal(|ui| {
                    if st.checking {
                        ui.spinner();
                    }
                    let resp = ui.label(RichText::new(text).color(color));
                    if let Some(h) = st.check.as_ref().and_then(|c| c.hint.clone()) {
                        resp.on_hover_text(h);
                    }
                });
                ui.add_space(2.0);
                ui.horizontal(|ui| self.robot_actions(ui, r, st, ok));
            });
        });
    }

    fn robot_actions(&mut self, ui: &mut Ui, r: &Robot, st: &RobotStatus, ok: bool) {
        let term = ops::terminal().map(|t| t.name()).unwrap_or_else(|| "a terminal".into());
        let btn = if ok { theme::primary(">_ Terminal") } else { egui::Button::new(">_ Terminal") };
        if ui.add_enabled(ok, btn).on_hover_text(format!("ssh {} in {term}", r.name)).clicked() {
            let m = ops::open_terminal(&r.name).unwrap_or_else(|e| format!("✖ {e}"));
            self.say(&m);
        }
        if self.has_vscode && ui.add_enabled(ok, egui::Button::new("VS Code")).on_hover_text(format!("Open /home/{} on {} in VS Code", r.user, r.name)).clicked() {
            let m = ops::open_vscode(&r.name, &r.user).unwrap_or_else(|e| format!("✖ {e}"));
            self.say(&m);
        }
        match st.state.as_ref().map(|s| &s.login) {
            Some(Login::KeyRefused) => {
                if ui.button("🔑 Authorize…").clicked() {
                    self.dialog = Some(Dialog::Authorize(vec![(r.name.clone(), String::new())]));
                }
            }
            Some(Login::HostKeyMismatch) => {
                if ui.button("Re-register…").clicked() {
                    let ip = st.state.as_ref().and_then(|s| s.ip.clone()).unwrap_or_default();
                    self.open_add(r.name.clone(), r.user.clone(), ip, true);
                }
            }
            Some(Login::NotFound) => {
                if ui.button("⟳ Retry").clicked() {
                    self.refresh_status(vec![r.name.clone()]);
                }
            }
            _ => {}
        }
    }

    fn robot_menu(&mut self, ui: &mut Ui, r: &Robot, st: &RobotStatus) {
        let ok = st.state.as_ref().is_some_and(|s| s.login == Login::Ok);
        ui.menu_button("☰", |ui| {
            if ui.button("⟳ Check again").clicked() {
                self.refresh_status(vec![r.name.clone()]);
                ui.close();
            }
            if ui.button(format!("📋 Copy `ssh {}`", r.name)).clicked() {
                ui.ctx().copy_text(format!("ssh {}", r.name));
                ui.close();
            }
            ui.separator();
            if ui.button("🔑 Authorize this PC…").clicked() {
                self.dialog = Some(Dialog::Authorize(vec![(r.name.clone(), String::new())]));
                ui.close();
            }
            if ui.add_enabled(ok, egui::Button::new("Show authorized keys")).clicked() {
                self.load_keys(vec![r.name.clone()]);
                self.page = Page::Access;
                ui.close();
            }
            ui.separator();
            if ui.add_enabled(ok, egui::Button::new("Enable shutdown…")).clicked() {
                self.dialog = Some(Dialog::EnableShutdown(vec![(r.name.clone(), String::new())]));
                ui.close();
            }
            if ui.add_enabled(ok, egui::Button::new(RichText::new("🔌 Shut down…").color(RED))).clicked() {
                self.dialog = Some(Dialog::Shutdown(vec![r.name.clone()]));
                ui.close();
            }
            ui.separator();
            if ui.button("Re-register at a new IP…").on_hover_text("After a reflash: record the host key it has now").clicked() {
                let ip = st.state.as_ref().and_then(|s| s.ip.clone()).unwrap_or_default();
                self.open_add(r.name.clone(), r.user.clone(), ip, true);
                ui.close();
            }
            if ui.button(RichText::new("Remove from fleet…").color(RED)).clicked() {
                self.dialog = Some(Dialog::Remove(r.name.clone()));
                ui.close();
            }
        });
    }

    fn setup_banner(&mut self, ui: &mut Ui) {
        let needs_setup = self
            .lock()
            .local_checks
            .as_ref()
            .is_some_and(|c| c.iter().any(|c| !c.ok && matches!(c.fix, Some(Fix::Install))));
        if !needs_setup || self.robots.is_empty() {
            return;
        }
        theme::banner(AMBER).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("⚠").color(AMBER).size(16.0));
                ui.vertical(|ui| {
                    ui.label(RichText::new("This PC is not fully set up for this fleet").strong());
                    ui.label(RichText::new("`ssh ROBOT` may not work until it is.").weak());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Details").clicked() {
                        self.page = Page::Setup;
                    }
                    if ui.add(theme::primary("🛠 Set up this PC")).clicked() {
                        self.install();
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    fn access_banner(&mut self, ui: &mut Ui) {
        let refused: Vec<String> = self
            .lock()
            .status
            .iter()
            .filter(|(_, s)| s.state.as_ref().is_some_and(|st| st.login == Login::KeyRefused))
            .map(|(n, _)| n.clone())
            .collect();
        if refused.is_empty() {
            return;
        }
        theme::banner(RED).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("🔑").color(RED).size(16.0));
                ui.vertical(|ui| {
                    ui.label(RichText::new(format!("This PC's key is not accepted by {}", refused.join(", "))).strong());
                    ui.label(
                        RichText::new("Authorize it with the robots' passwords, or copy the key to a PC that has access and grant it there.")
                            .weak(),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(k) = &self.own_key {
                        if ui.button("📋 Copy key").clicked() {
                            ui.ctx().copy_text(k.line());
                            self.say("copied this PC's public key");
                        }
                    }
                    if ui.add(theme::primary("🔑 Authorize…")).clicked() {
                        self.dialog = Some(Dialog::Authorize(refused.iter().map(|n| (n.clone(), String::new())).collect()));
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    fn page_setup(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.page_setup_inner(ui));
    }

    fn page_header(ui: &mut Ui, title: &str, subtitle: &str) {
        ui.heading(RichText::new(title).strong());
        ui.label(RichText::new(subtitle).weak());
        ui.add_space(10.0);
    }

    fn page_setup_inner(&mut self, ui: &mut Ui) {
        Self::page_header(ui, "Set up this PC", "Makes `ssh ROBOT` work on this PC, whatever the robot's current IP.");
        let busy = self.busy("Setting up this PC");
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, step) in [
                "Checks that ssh, ssh-keyscan, ssh-keygen and ip are installed",
                "Installs this program to ~/.local/bin (ssh runs it to find robots) and a menu entry",
                "Copies the robots' host keys into ~/.ssh/known_hosts_robots",
                "Creates an SSH key (~/.ssh/id_ed25519) if this PC has none",
                "Writes the robot block at the top of ~/.ssh/config (backing up the old file)",
            ]
            .iter()
            .enumerate()
            {
                ui.horizontal(|ui| {
                    theme::pill(ui, ACCENT, &(i + 1).to_string());
                    ui.label(*step);
                });
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let btn = theme::primary("🛠  Set up this PC").min_size([180.0, 32.0].into());
                if ui.add_enabled(!busy && self.fleet.is_some(), btn).clicked() {
                    self.install();
                }
                if busy {
                    ui.spinner();
                }
                ui.label(RichText::new("Safe to run again; do so after pulling fleet changes.").weak());
            });
        });

        let (local, status) = {
            let s = self.lock();
            (s.local_checks.clone(), s.status.clone())
        };
        let mut checks = local.unwrap_or_default();
        for r in &self.robots {
            match status.get(&r.name) {
                Some(RobotStatus { check: Some(c), checking: false, .. }) => checks.push(c.clone()),
                Some(RobotStatus { checking: true, .. }) => checks.push(Check {
                    ok: true,
                    msg: format!("{}: checking…", r.name),
                    hint: None,
                    fix: None,
                }),
                _ => {}
            }
        }
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Checks").size(17.0).strong());
            let problems = checks.iter().filter(|c| !c.ok).count();
            if !checks.is_empty() {
                if problems == 0 {
                    theme::pill(ui, GREEN, "all good");
                } else {
                    theme::pill(ui, RED, &format!("{problems} to fix"));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⟳ Run checks").clicked() {
                    self.run_local_checks();
                    let n = self.names();
                    self.refresh_status(n);
                }
            });
        });
        ui.add_space(4.0);
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for c in &checks {
                ui.horizontal(|ui| {
                    if c.ok {
                        ui.colored_label(GREEN, "✔");
                    } else {
                        ui.colored_label(RED, "✖");
                    }
                    ui.label(&c.msg);
                    if let Some(fix) = &c.fix {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| self.fix_button(ui, fix));
                    }
                });
                // The fix button already says what the hint would.
                let hint = c.hint.as_ref().filter(|h| !(matches!(c.fix, Some(Fix::Install)) && h.as_str() == "Set up this PC"));
                if let Some(h) = hint {
                    ui.horizontal(|ui| {
                        ui.add_space(22.0);
                        ui.label(RichText::new(h.to_string()).weak());
                    });
                }
            }
            if checks.is_empty() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.weak("checking…");
                });
            }
        });

        ui.add_space(14.0);
        ui.label(RichText::new("Files on this PC").size(17.0).strong());
        ui.add_space(4.0);
        theme::card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("paths").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                for (k, v) in [
                    ("ssh key", sshconf::key_path()),
                    ("ssh config", sshconf::config_path()),
                    ("host key registry", finder::registry_path()),
                    ("last-IP cache", finder::cache_path()),
                    ("ssh helper", ops::installed_bin()),
                ] {
                    ui.label(RichText::new(k).weak());
                    ui.monospace(v.display().to_string());
                    ui.end_row();
                }
            });
        });
    }

    fn fix_button(&mut self, ui: &mut Ui, fix: &Fix) {
        match fix {
            Fix::Install => {
                if ui.small_button("Set up this PC").clicked() {
                    self.install();
                }
            }
            Fix::AddRobot => {
                if ui.small_button("Add robot…").clicked() {
                    self.open_add(String::new(), String::new(), String::new(), false);
                }
            }
            Fix::Authorize(n) => {
                if ui.small_button("Authorize…").clicked() {
                    self.dialog = Some(Dialog::Authorize(vec![(n.clone(), String::new())]));
                }
            }
            Fix::Reregister { name, ip } => {
                if ui.small_button("Re-register…").clicked() {
                    let user = self.user_of(name);
                    self.open_add(name.clone(), user, ip.clone(), true);
                }
            }
        }
    }

    fn page_access(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            Self::page_header(ui, "Access", "Which PCs may log in to the robots. Each PC has its own key; revoking one shuts out only that PC.");

            ui.label(RichText::new("This PC's key").size(17.0).strong());
            ui.add_space(4.0);
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                match self.own_key.clone() {
                    Some(k) => {
                        ui.horizontal(|ui| {
                            ui.monospace(k.fingerprint());
                            ui.label(RichText::new(k.label()).weak());
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("📋 Copy public key").clicked() {
                                    ui.ctx().copy_text(k.line());
                                    self.say("copied this PC's public key");
                                }
                            });
                        });
                        ui.label(
                            RichText::new("Give it to someone with access, who grants it below; or authorize with the robots' passwords on the Robots page.")
                                .weak(),
                        );
                    }
                    None => {
                        ui.horizontal(|ui| {
                            ui.colored_label(AMBER, format!("no {} yet", sshconf::pubkey_path().display()));
                            if ui.add(theme::primary("Set up this PC")).clicked() {
                                self.install();
                            }
                        });
                    }
                }
            });

            ui.add_space(14.0);
            ui.label(RichText::new("Let another PC in").size(17.0).strong());
            ui.add_space(4.0);
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label("Paste the other PC's public key (its ~/.ssh/id_ed25519.pub, or the key text it shows):");
                ui.add(
                    egui::TextEdit::multiline(&mut self.grant_text)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .code_editor()
                        .hint_text("ssh-ed25519 AAAA… user@pc"),
                );
                let parsed = fleet::key_from_arg(&self.grant_text);
                match &parsed {
                    Some(k) => {
                        ui.horizontal(|ui| {
                            ui.colored_label(GREEN, "✔");
                            ui.monospace(k.fingerprint());
                            ui.label(k.label());
                        });
                    }
                    None if !self.grant_text.trim().is_empty() => {
                        ui.colored_label(RED, "not a public key");
                    }
                    None => {}
                }
                if self.grant_targets.is_empty() {
                    self.grant_targets = self.names().into_iter().collect();
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("On:");
                    for n in self.names() {
                        let mut on = self.grant_targets.contains(&n);
                        if ui.checkbox(&mut on, &n).changed() {
                            if on {
                                self.grant_targets.insert(n);
                            } else {
                                self.grant_targets.remove(&n);
                            }
                        }
                    }
                });
                let targets: Vec<String> = self.names().into_iter().filter(|n| self.grant_targets.contains(n)).collect();
                if ui.add_enabled(parsed.is_some() && !targets.is_empty(), theme::primary("Grant access")).clicked() {
                    let key = parsed.unwrap();
                    self.say("── Grant");
                    self.spawn("Granting access", move |w| {
                        ops::grant(&key, &targets, &|m| w.say(m));
                    });
                }
            });

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Keys on the robots").size(17.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("⟳ Load from all robots").clicked() {
                        let n = self.names();
                        self.load_keys(n);
                    }
                });
            });
            ui.add_space(4.0);
            let keys = self.lock().keys.clone();
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if keys.is_empty() {
                    ui.weak("Not loaded yet: press Load from all robots.");
                }
                for n in self.names() {
                    let Some(state) = keys.get(&n) else { continue };
                    egui::CollapsingHeader::new(RichText::new(&n).strong()).id_salt(("keys", &n)).default_open(true).show(ui, |ui| match state {
                        KeysState::Loading => {
                            ui.spinner();
                        }
                        KeysState::Failed(e) => {
                            ui.colored_label(RED, format!("✖ {e}"));
                        }
                        KeysState::Loaded(list) => {
                            if list.is_empty() {
                                ui.weak("no keys");
                            }
                            egui::Grid::new(("keylist", &n)).striped(true).num_columns(4).spacing([14.0, 6.0]).show(ui, |ui| {
                                for e in list {
                                    ui.monospace(e.key.fingerprint());
                                    let mut label = RichText::new(e.key.label());
                                    if e.mine {
                                        label = label.strong();
                                    }
                                    ui.label(label);
                                    if e.mine {
                                        theme::pill(ui, GREEN, "this PC");
                                    } else {
                                        ui.label("");
                                    }
                                    ui.horizontal(|ui| {
                                        if ui.small_button("Revoke here").clicked() {
                                            self.open_revoke(Who::Blob(e.key.blob.clone()), e.key.label().to_string(), vec![n.clone()]);
                                        }
                                        if ui.small_button("Revoke everywhere").clicked() {
                                            self.open_revoke(Who::Blob(e.key.blob.clone()), e.key.label().to_string(), self.names());
                                        }
                                    });
                                    ui.end_row();
                                }
                            });
                        }
                    });
                }
            });

            ui.add_space(14.0);
            ui.label(RichText::new("Revoke a lost PC").size(17.0).strong());
            ui.add_space(4.0);
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label("By its key's comment (e.g. user@laptop), its SHA256:… fingerprint, or its public key text:");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.revoke_text).desired_width(420.0).hint_text("user@laptop"));
                    let btn = egui::Button::new(RichText::new("Revoke on all robots…").color(RED));
                    if ui.add_enabled(!self.revoke_text.trim().is_empty(), btn).clicked() {
                        let who = Who::parse(&self.revoke_text);
                        let label = self.revoke_text.trim().to_string();
                        self.open_revoke(who, label, self.names());
                    }
                });
            });
        });
    }

    fn open_revoke(&mut self, who: Who, label: String, robots: Vec<String>) {
        let mine = self.own_key.as_ref().is_some_and(|k| match &who {
            Who::Blob(b) => &k.blob == b,
            Who::Fingerprint(f) => &k.fingerprint() == f,
            Who::Comment(c) => &k.comment == c,
        });
        self.dialog = Some(Dialog::Revoke { who, label, robots, mine, force: false });
    }

    fn page_network(&mut self, ui: &mut Ui) {
        let (scan, scanning) = {
            let s = self.lock();
            (s.scan.clone(), s.scanning)
        };
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Network").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!scanning, theme::primary("📡 Scan for SSH hosts")).clicked() {
                    self.scan();
                }
                if scanning {
                    ui.label(RichText::new("probing every address on this PC's networks…").weak());
                    ui.spinner();
                }
            });
        });
        ui.label(
            RichText::new(
                "Every machine with an open SSH port on this PC's networks. Robots are recognised by their host key; \
                 a new robot shows up unnamed, ready to add.",
            )
            .weak(),
        );
        ui.add_space(10.0);
        let Some(scan) = scan else {
            if !scanning {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| ui.label(RichText::new("Not scanned yet").weak()));
            }
            return;
        };
        ui.horizontal_wrapped(|ui| {
            theme::pill(ui, ACCENT, &format!("{} SSH hosts", scan.hosts.len()));
            ui.label(RichText::new(if scan.nets.is_empty() { "no network".into() } else { scan.nets.join(", ") }).weak());
            if !scan.missing.is_empty() {
                theme::pill(ui, AMBER, &format!("not found: {}", scan.missing.join(", ")));
            }
        });
        for n in &scan.notes {
            ui.colored_label(AMBER, n);
        }
        ui.add_space(6.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Grid::new("scan").striped(true).num_columns(4).spacing([20.0, 8.0]).show(ui, |ui| {
                    for h in ["Address", "Robot", "Host key", ""] {
                        ui.label(RichText::new(h).weak());
                    }
                    ui.end_row();
                    for h in &scan.hosts {
                        ui.monospace(&h.ip);
                        match &h.name {
                            Some(n) => theme::pill(ui, GREEN, n),
                            None => ui.weak("–"),
                        };
                        ui.monospace(h.fingerprint().unwrap_or_else(|| "(no host key)".into()));
                        if h.name.is_none() && !h.keys.is_empty() {
                            if ui.small_button("➕ Add as robot…").clicked() {
                                self.open_add(String::new(), String::new(), h.ip.clone(), false);
                            }
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
            });
        });
    }

    fn page_fleet(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            Self::page_header(
                ui,
                "Fleet & git",
                "A fleet is a directory with robots.conf (robot name and login user) and known_hosts_robots \
                 (the robots' public host keys). Keep it in git so every PC shares it.",
            );
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label("Directory");
                    ui.add(egui::TextEdit::singleline(&mut self.fleet_input).desired_width(460.0).hint_text("/path/to/fleet"));
                });
                let dir = PathBuf::from(self.fleet_input.trim());
                let has_conf = dir.join(fleet::CONF_NAME).is_file();
                ui.horizontal(|ui| {
                    if ui.add_enabled(has_conf, theme::primary("Open fleet")).clicked() {
                        self.open_fleet(Fleet::new(&dir));
                        self.page = Page::Robots;
                    }
                    if ui
                        .add_enabled(!has_conf && !self.fleet_input.trim().is_empty(), egui::Button::new("Create new fleet here"))
                        .on_hover_text("Writes an empty robots.conf and known_hosts_robots")
                        .clicked()
                    {
                        match Fleet::create(&dir) {
                            Ok(f) => {
                                self.say(&format!("created a new fleet in {}", f.dir.display()));
                                self.open_fleet(f);
                                self.page = Page::Robots;
                            }
                            Err(e) => self.say(&format!("✖ {e}")),
                        }
                    }
                    if !self.fleet_input.trim().is_empty() {
                        if has_conf {
                            theme::pill(ui, GREEN, "robots.conf found");
                        } else {
                            ui.weak("no robots.conf there");
                        }
                    }
                });
                let recent: Vec<PathBuf> = self.settings.recent.iter().filter(|d| d.join(fleet::CONF_NAME).is_file()).cloned().collect();
                if recent.len() > 1 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Recent:").weak());
                        for d in recent {
                            if ui.small_button(d.display().to_string()).clicked() {
                                self.open_fleet(Fleet::new(&d));
                            }
                        }
                    });
                }
            });

            let Some(f) = self.fleet.clone() else {
                ui.add_space(10.0);
                ui.colored_label(AMBER, "Open a fleet directory (for example a clone of the robot-ssh repo) or create a new one.");
                return;
            };

            ui.add_space(14.0);
            ui.label(RichText::new(fleet::CONF_NAME).size(17.0).strong());
            ui.add_space(4.0);
            let mut text = self.conf_text.clone();
            ui.add(egui::TextEdit::multiline(&mut text).code_editor().desired_width(f32::INFINITY).interactive(false));

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Sharing through git").size(17.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("⟳").on_hover_text("Read git status again").clicked() {
                        self.refresh_git();
                    }
                });
            });
            ui.add_space(4.0);
            let git = self.lock().git.clone();
            theme::card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                match git {
                    None => {
                        ui.spinner();
                    }
                    Some(GitInfo { repo: None, .. }) => {
                        ui.label("This fleet directory is not in a git repository.  Copy robots.conf and known_hosts_robots to other PCs some other way.");
                    }
                    Some(g) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("repository").weak());
                            ui.monospace(g.repo.unwrap_or_default());
                            ui.label(RichText::new("branch").weak());
                            ui.monospace(&g.branch);
                            ui.label(RichText::new(&g.ahead_behind).weak());
                        });
                        if g.fleet_changes.is_empty() {
                            theme::pill(ui, GREEN, "fleet files committed");
                        } else {
                            theme::pill(ui, AMBER, "uncommitted fleet changes");
                            for c in &g.fleet_changes {
                                ui.monospace(c);
                            }
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("⬇ Pull and set up again").on_hover_text("git pull --ff-only, then Set up this PC").clicked() {
                                self.say("── Pull fleet changes");
                                let fl = f.clone();
                                self.spawn("Pulling", move |w| {
                                    if ops::git_pull(&fl, &|m| w.say(m)) {
                                        let ok = ops::install(&fl, &|m| w.say(m));
                                        let names: Vec<String> = fl.load().unwrap_or_default().into_iter().map(|r| r.name).collect();
                                        let checks = ops::doctor_local(&fl);
                                        let info = ops::git_info(&fl);
                                        w.with(|s| {
                                            s.reload_fleet = true;
                                            s.local_checks = Some(checks);
                                            s.git = Some(info);
                                            if ok {
                                                s.refresh_status = names;
                                            }
                                        });
                                    }
                                });
                            }
                            if ui
                                .add_enabled(!g.fleet_changes.is_empty(), egui::Button::new("⬆ Commit and push fleet files…"))
                                .on_hover_text("Commits only robots.conf and known_hosts_robots")
                                .clicked()
                            {
                                self.dialog = Some(Dialog::Push { message: "robot-ssh: update robot fleet".into() });
                            }
                        });
                    }
                }
            });
        });
    }

    // ── dialogs ─────────────────────────────────────────────────────────────

    fn open_add(&mut self, name: String, user: String, ip: String, replace: bool) {
        self.lock().preview = None;
        self.dialog = Some(Dialog::Add(AddForm { name, user, ip, replace }));
    }

    /// Draw the open dialog; returns false when it should close.
    fn dialog_ui(&mut self, ui: &mut Ui, d: &mut Dialog) -> bool {
        let mut keep = true;
        match d {
            Dialog::Add(form) => {
                ui.heading(if form.replace { format!("Re-register {}", form.name) } else { "Add a robot".into() });
                if form.replace {
                    ui.label("Records the host key the robot has now (after a reflash or OS reinstall).");
                } else {
                    ui.label("The robot must be on, on this network, with SSH running.");
                }
                ui.add_space(4.0);
                egui::Grid::new("addform").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    ui.label("Name");
                    ui.add_enabled(!form.replace, egui::TextEdit::singleline(&mut form.name).hint_text("its hostname, e.g. charizard"));
                    ui.end_row();
                    ui.label("Login user");
                    ui.add_enabled(!form.replace, egui::TextEdit::singleline(&mut form.user).hint_text("e.g. ubuntu"));
                    ui.end_row();
                    ui.label("Current IP");
                    ui.text_edit_singleline(&mut form.ip);
                    ui.end_row();
                });
                let (name, user, ip) = (form.name.trim().to_string(), form.user.trim().to_string(), form.ip.trim().to_string());
                let valid = ops::validate_new_robot(&name, &user);
                let exists = self.robots.iter().any(|r| r.name == name);
                if let Err(e) = &valid {
                    if !name.is_empty() && !user.is_empty() {
                        ui.colored_label(RED, e);
                    }
                }
                if exists && !form.replace {
                    ui.colored_label(AMBER, format!("{name} is already in the fleet; adding replaces its host key and user"));
                }
                let preview = self.lock().preview.clone().filter(|p| p.name == name && p.ip == ip);
                ui.add_space(6.0);
                let mut add_keys = None;
                match &preview {
                    None => {}
                    Some(Preview { result: None, .. }) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("asking {ip} for its host key…"));
                        });
                    }
                    Some(Preview { result: Some(Err(e)), .. }) => {
                        ui.colored_label(RED, format!("✖ {e}"));
                    }
                    Some(Preview { result: Some(Ok(keys)), .. }) => {
                        ui.label(format!("{ip} identifies itself with:"));
                        for (kt, blob) in keys {
                            ui.monospace(format!("  {kt:<20} {}", finder::fingerprint(blob)));
                        }
                        ui.label(
                            RichText::new(
                                "To be sure it is the right machine, compare with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the robot.",
                            )
                            .weak(),
                        );
                        add_keys = Some(keys.clone());
                    }
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let can = valid.is_ok() && !ip.is_empty();
                    let lookup = if add_keys.is_none() { theme::primary("Look up host key") } else { egui::Button::new("Look up again") };
                    if ui.add_enabled(can, lookup).clicked() {
                        self.lock().preview = Some(Preview { name: name.clone(), ip: ip.clone(), result: None });
                        let (n, i) = (name.clone(), ip.clone());
                        self.spawn("Looking up host key", move |w| {
                            let r = finder::fetch_keys_for(&n, &i, finder::SSH_PORT);
                            w.with(|s| {
                                if let Some(p) = &mut s.preview {
                                    if p.name == n && p.ip == i {
                                        p.result = Some(r);
                                    }
                                }
                            });
                        });
                    }
                    let busy = self.busy("Adding robot");
                    if ui.add_enabled(can && add_keys.is_some() && !busy, theme::primary("Trust this key and add")).clicked() {
                        let keys = add_keys.clone().unwrap();
                        let Some(fl) = self.fleet.clone() else { return };
                        let (n, u, i) = (name.clone(), user.clone(), ip.clone());
                        self.say(&format!("── Add {n}"));
                        self.spawn("Adding robot", move |w| match ops::add_robot(&fl, &n, &u, &i, &keys, &|m| w.say(m)) {
                            Ok(()) => {
                                let checks = ops::doctor_local(&fl);
                                let info = ops::git_info(&fl);
                                w.with(|s| {
                                    s.reload_fleet = true;
                                    s.close_dialog = true;
                                    s.refresh_status = vec![n.clone()];
                                    s.local_checks = Some(checks);
                                    s.git = Some(info);
                                });
                            }
                            Err(e) => w.say(&format!("✖ {e}")),
                        });
                    }
                    if busy {
                        ui.spinner();
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }

            Dialog::Authorize(list) => {
                ui.heading("Authorize this PC");
                ui.label("Copies this PC's public key to each robot's ~/.ssh/authorized_keys, logging in once with the robot user's password.");
                ui.label(RichText::new("Passwords are passed to ssh only and are not stored.").weak());
                ui.add_space(6.0);
                egui::Grid::new("pw").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    for (n, pw) in list.iter_mut() {
                        let user = self.user_of(n);
                        ui.label(format!("{user}@{n}"));
                        ui.add(egui::TextEdit::singleline(pw).password(true).desired_width(220.0).hint_text("password"));
                        ui.end_row();
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ready = list.iter().any(|(_, p)| !p.is_empty()) && self.own_key.is_some();
                    if ui.add_enabled(ready, theme::primary("Authorize")).clicked() {
                        let jobs: Vec<(String, String)> = list.drain(..).filter(|(_, p)| !p.is_empty()).collect();
                        self.say("── Authorize this PC");
                        self.spawn("Authorizing", move |w| {
                            let mut done = Vec::new();
                            for (n, pw) in jobs {
                                ops::authorize(&n, &pw, &|m| w.say(m));
                                done.push(n);
                            }
                            w.with(|s| s.refresh_status = done);
                        });
                        keep = false;
                    }
                    if self.own_key.is_none() {
                        ui.colored_label(AMBER, "this PC has no key yet: set it up first");
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }

            Dialog::EnableShutdown(list) => {
                ui.heading("Enable remote shutdown");
                ui.label(format!(
                    "Once per robot: installs a sudoers rule letting the robot user run `systemctl poweroff` \
                     without a password (checked with visudo first).  Needs the user's sudo password once."
                ));
                ui.add_space(6.0);
                egui::Grid::new("sudo").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    for (n, pw) in list.iter_mut() {
                        let user = self.user_of(n);
                        ui.label(format!("sudo password of {user}@{n}"));
                        ui.add(egui::TextEdit::singleline(pw).password(true).desired_width(220.0));
                        ui.end_row();
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(list.iter().any(|(_, p)| !p.is_empty()), theme::primary("Enable")).clicked() {
                        let jobs: Vec<(String, String, String)> = list
                            .drain(..)
                            .filter(|(_, p)| !p.is_empty())
                            .map(|(n, p)| {
                                let u = self.user_of(&n);
                                (n, u, p)
                            })
                            .collect();
                        self.say("── Enable shutdown");
                        self.spawn("Enabling shutdown", move |w| {
                            for (n, u, p) in jobs {
                                ops::enable_shutdown(&n, &u, &p, &|m| w.say(m));
                            }
                        });
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }

            Dialog::Shutdown(names) => {
                ui.heading("Power off");
                ui.label(format!("Power off {}?", names.join(", ")));
                ui.label(RichText::new("They will need someone at the robot to switch them on again.").weak());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("🔌 Power off").color(RED).strong()).clicked() {
                        let names = names.clone();
                        self.say("── Shut down");
                        self.spawn("Shutting down", move |w| {
                            ops::shutdown(&names, &|m| w.say(m));
                            w.with(|s| {
                                for n in &names {
                                    s.status.remove(n);
                                }
                            });
                        });
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }

            Dialog::Remove(name) => {
                ui.heading(format!("Remove {name}"));
                ui.label(format!(
                    "Removes {name} from robots.conf and known_hosts_robots, and from this PC's ssh setup.  \
                     The robot itself is not changed.  Commit and push afterwards so other PCs drop it too."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Remove").color(RED).strong()).clicked() {
                        if let Some(fl) = self.fleet.clone() {
                            let n = name.clone();
                            self.spawn("Removing robot", move |w| {
                                if let Err(e) = ops::remove_robot(&fl, &n, &|m| w.say(m)) {
                                    w.say(&format!("✖ {e}"));
                                }
                                let checks = ops::doctor_local(&fl);
                                let info = ops::git_info(&fl);
                                w.with(|s| {
                                    s.reload_fleet = true;
                                    s.local_checks = Some(checks);
                                    s.git = Some(info);
                                });
                            });
                        }
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }

            Dialog::Revoke { who, label, robots, mine, force } => {
                ui.heading("Revoke access");
                let what = match who {
                    Who::Blob(b) => format!("the key {} ({label})", finder::fingerprint(b)),
                    Who::Fingerprint(f) => format!("the key {f}"),
                    Who::Comment(c) => format!("every key with the comment '{c}'"),
                };
                ui.label(format!("Remove {what} from: {}?", robots.join(", ")));
                if *mine {
                    ui.add_space(4.0);
                    ui.colored_label(RED, "That is THIS PC's key: it will lose access to these robots.");
                    ui.checkbox(force, "I understand, remove it anyway");
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!*mine || *force, egui::Button::new(RichText::new("Revoke").color(RED).strong())).clicked() {
                        let (who, robots, force) = (who.clone(), robots.clone(), *force);
                        self.say("── Revoke");
                        self.spawn("Revoking", move |w| {
                            ops::revoke(&who, &robots, force, &|m| w.say(m));
                            let reloaded: Vec<(String, KeysState)> = robots
                                .iter()
                                .map(|n| {
                                    (n.clone(), match ops::list_keys(n) {
                                        Ok(k) => KeysState::Loaded(k),
                                        Err(e) => KeysState::Failed(e),
                                    })
                                })
                                .collect();
                            w.with(|s| s.keys.extend(reloaded));
                        });
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }

            Dialog::Push { message } => {
                ui.heading("Commit and push");
                ui.label("Commits robots.conf and known_hosts_robots only (anything else you have staged stays staged), then pushes.");
                ui.horizontal(|ui| {
                    ui.label("Message:");
                    ui.add(egui::TextEdit::singleline(message).desired_width(360.0));
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!message.trim().is_empty(), theme::primary("Commit and push")).clicked() {
                        if let Some(fl) = self.fleet.clone() {
                            let msg = message.trim().to_string();
                            self.say("── Commit and push");
                            self.spawn("Pushing", move |w| {
                                ops::git_commit_push(&fl, &msg, &|m| w.say(m));
                                let info = ops::git_info(&fl);
                                w.with(|s| s.git = Some(info));
                            });
                        }
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            }
        }
        keep
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.handle_requests();
        #[cfg(debug_assertions)]
        self.debug_screenshot(ui);

        let bar = egui::Frame::new().fill(theme::sidebar_fill(ui)).inner_margin(egui::Margin::symmetric(14, 9));
        egui::Panel::top("top").frame(bar).show(ui, |ui| {
            self.top_bar(ui);
        });
        let log_frame = egui::Frame::new().fill(theme::sidebar_fill(ui)).inner_margin(egui::Margin::symmetric(14, 6));
        if self.log_open {
            egui::Panel::bottom("log").frame(log_frame).resizable(true).default_size(200.0).show(ui, |ui| {
                self.log_panel(ui);
            });
        } else {
            egui::Panel::bottom("log_bar").frame(log_frame).resizable(false).show(ui, |ui| {
                self.log_bar(ui);
            });
        }
        let side = egui::Frame::new().fill(theme::sidebar_fill(ui)).inner_margin(egui::Margin::symmetric(10, 4));
        egui::Panel::left("nav").frame(side).resizable(false).exact_size(190.0).show(ui, |ui| {
            self.nav(ui);
        });
        let main = egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(egui::Margin::same(20));
        egui::CentralPanel::default().frame(main).show(ui, |ui| match self.page {
            Page::Robots => self.page_robots(ui),
            Page::Setup => self.page_setup(ui),
            Page::Access => self.page_access(ui),
            Page::Network => self.page_network(ui),
            Page::Fleet => self.page_fleet(ui),
        });

        if let Some(mut d) = self.dialog.take() {
            let ctx = ui.ctx().clone();
            let mut keep = true;
            let resp = egui::Modal::new(egui::Id::unique("dialog")).show(&ctx, |ui| {
                ui.set_max_width(560.0);
                keep = self.dialog_ui(ui, &mut d);
            });
            if resp.should_close() {
                keep = false;
            }
            // A dialog may have opened another one, or a task may have closed it.
            if keep && self.dialog.is_none() && !self.lock().close_dialog {
                self.dialog = Some(d);
            }
        }
    }
}

#[cfg(debug_assertions)]
impl App {
    /// Development aid: ROBOT_SSH_GUI_SHOT=out.ppm [ROBOT_SSH_GUI_PAGE=setup]
    /// saves the window after a few seconds and exits.
    fn debug_screenshot(&mut self, ui: &mut Ui) {
        let Ok(path) = std::env::var("ROBOT_SSH_GUI_SHOT") else { return };
        // Ignore mouse and keyboard: the window may open under the cursor.
        ui.ctx().input_mut(|i| {
            i.events.clear();
            i.pointer = Default::default();
        });
        let t = ui.ctx().input(|i| i.time);
        if t < 0.1 {
            self.page = match std::env::var("ROBOT_SSH_GUI_PAGE").as_deref() {
                Ok("setup") => Page::Setup,
                Ok("access") => Page::Access,
                Ok("network") => Page::Network,
                Ok("fleet") => Page::Fleet,
                _ => Page::Robots,
            };
            if std::env::var("ROBOT_SSH_GUI_PAGE").as_deref() == Ok("add") {
                self.open_add("bot3".into(), "ubuntu".into(), "192.168.100.40".into(), false);
            }
        }
        ui.ctx().request_repaint();
        if t > 6.0 && !self.lock().log.iter().any(|l| l == "<shot>") {
            self.lock().log.push("<shot>".into());
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                let mut out = format!("P6\n{} {}\n255\n", img.width(), img.height()).into_bytes();
                for p in img.pixels() {
                    out.extend([p.r(), p.g(), p.b()]);
                }
                let _ = std::fs::write(&path, out);
                std::process::exit(0);
            })));
        }
    }
}
