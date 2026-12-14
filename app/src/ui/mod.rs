//! Het venster (egui): inloggen → plannen (in drie stappen) → opvolgen; daarnaast het tabblad "Vrije plaatsen".
mod faq;
mod floorplan;
mod login_view;
mod plan_view;
mod status_view;
mod theme;
mod watch_view;
mod weblogin;

use crate::api::{self, Friend, Location, Me, UpcomingDay, Zone};
use crate::backend::{self, Check, Plan, Scheduled, Session, AUTO};
use crate::engine;
use crate::update;
use crate::util::*;
use crate::win;
use egui::{pos2, vec2, Align, Color32, Context, Layout, Rect, Sense, Stroke, Theme, Ui, UiBuilder, ViewportCommand};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use theme::*;

static CTX: Mutex<Option<Context>> = Mutex::new(None);
static ALIVE: AtomicBool = AtomicBool::new(false);
/// Is er een venster? (Zo ja, dan stopt de app niet vanzelf als de motor klaar is.)
pub fn visible() -> bool { ALIVE.load(Ordering::SeqCst) }
/// Haalt het venster naar voren (gevraagd door een tweede start van de exe).
pub fn wake() {
    if let Some(c) = lock(&CTX).as_ref() {
        c.send_viewport_cmd(ViewportCommand::Minimized(false));
        c.send_viewport_cmd(ViewportCommand::Focus);
        c.request_repaint();
    }
}

/// Werk in de achtergrond waarvan het venster het resultaat afwacht.
pub struct Job<T> { rx: mpsc::Receiver<T> }
impl<T: Send + 'static> Job<T> {
    pub fn spawn(ctx: &Context, f: impl FnOnce() -> T + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || { let _ = tx.send(f()); ctx.request_repaint(); });
        Job { rx }
    }
    pub fn poll(&self) -> Option<T> { self.rx.try_recv().ok() }
}
/// Neemt het resultaat van een taak als het er is (en ruimt de taak dan op).
fn take<T: Send + 'static>(slot: &mut Option<Job<T>>) -> Option<T> {
    let v = slot.as_ref()?.poll()?;
    *slot = None;
    Some(v)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum View { Loading, Login, Plan, Status, Watch }
struct Boot { session: Session }
#[derive(Clone, Copy, PartialEq)]
enum Mode { Auto, Wait }

pub struct App {
    view: View,
    boot: Option<Job<Boot>>,
    me: Option<Me>,
    plan: Plan,
    plan_job: Option<Job<Plan>>,
    toast: Option<(String, Instant)>,
    faq_open: bool,
    faq_sel: usize,
    confirm_close: bool,
    /// Sluiten gevraagd terwijl er naar vrije plaatsen gekeken wordt; `allow_close` = toch sluiten.
    confirm_close_watch: bool,
    allow_close: bool,
    /// Bovenaan gekozen: het tabblad "Vrije plaatsen" in plaats van "Reserveren".
    watch_tab: bool,
    confirm_logout: bool,
    logout_job: Option<Job<Plan>>,
    // inloggen
    login_msg: Option<String>,
    web: Option<weblogin::WebLogin>,
    web_failed: bool,
    web_request: bool,
    noext_open: bool,
    alt_open: bool,
    cookie_text: String,
    manual_job: Option<Job<Result<Me, String>>>,
    manual_msg: Option<String>,
    edge_mode: bool,
    edge_reading: bool,
    // plannen
    loc: i64,
    locations: Vec<Location>,
    loc_job: Option<Job<Vec<Location>>>,
    days: Option<Result<Vec<UpcomingDay>, String>>,
    days_job: Option<Job<(i64, Result<Vec<UpcomingDay>, String>)>>,
    friends: Vec<Friend>,
    friends_job: Option<Job<Vec<Friend>>>,
    friends_loaded: bool,
    zones: Vec<Zone>,
    zones_job: Option<Job<(i64, Vec<Zone>)>>,
    /// Grondplan van de locatie (per verdieping), de getoonde verdieping en of het grote venster open is.
    floors: Vec<floorplan::Floor>,
    floors_job: Option<Job<(i64, Vec<floorplan::Floor>)>>,
    floor_tab: Option<i64>,
    plan_big: bool,
    /// Voorkeur voor zones, in volgorde van aanklikken.
    zone_sel: Vec<i64>,
    day_sel: BTreeSet<String>,
    cur_day: Option<String>,
    slots: BTreeSet<i64>,
    friend_sel: BTreeSet<String>,
    mode: Mode,
    /// Stap van het plannen: 0 = waar en wanneer, 1 = extra's, 2 = starten.
    plan_step: usize,
    plan_scroll_top: bool,
    /// De test in stap 3 (op de keuze die nog niet gepland is).
    draft_job: Option<Job<Vec<Check>>>,
    draft_checks: Option<Vec<Check>>,
    submit_job: Option<Job<Result<Scheduled, String>>>,
    submit_err: Option<String>,
    last_dismissed: bool,
    last: Option<engine::SavedResult>,
    last_read: Option<Instant>,
    // status
    check_job: Option<Job<Vec<Check>>>,
    checks: Option<(Vec<Check>, Instant)>,
    show_log: bool,
    confirm_cancel: bool,
    cancel_job: Option<Job<Plan>>,
    last_plan_refresh: Instant,
    // hulp bij het nakijken van de schermen (alleen met BLOKMAP_UI / BLOKMAP_SHOT). Vlaggen: weblogin, manual, faq, log,
    // pickN (N dagen kiezen), zones, friends, allfriends, planbig, bottom, submit, check (test op het opvolgscherm of in
    // stap 3), update, updbar (nep-update in de bovenbalk), watch (tabblad Vrije plaatsen), step2, step3 (die stap openen).
    debug: Vec<String>,
    started: Instant,
    shot_done: bool,
    dbg_done: [bool; 5],
    first_frame: bool,
    /// Start met `--watch`: het venster hoort geminimaliseerd te openen.
    start_min: bool,
    /// Nieuwere versie op GitHub, als die er is, en het installeren ervan.
    update: Option<update::Update>,
    update_job: Option<Job<Option<update::Update>>>,
    install_job: Option<Job<Result<(), String>>>,
    /// Alles van het scherm "Vrije plaatsen" (zie `watch_view.rs`).
    watch: watch_view::WatchUi,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install(&cc.egui_ctx);
        // Thema: BLOKMAP_THEME (voor de tests) gaat voor, dan je eigen keuze, anders volgt de app Windows.
        let saved = setting("theme").and_then(|v| v.as_str().map(str::to_string));
        match env("BLOKMAP_THEME").or(saved).as_deref() {
            Some("dark") => cc.egui_ctx.set_theme(Theme::Dark),
            Some("light") => cc.egui_ctx.set_theme(Theme::Light),
            _ => {}
        }
        *lock(&CTX) = Some(cc.egui_ctx.clone());
        ALIVE.store(true, Ordering::SeqCst);
        let debug: Vec<String> = env("BLOKMAP_UI").map(|s| s.split(',').map(|x| x.trim().to_string()).collect()).unwrap_or_default();
        let mut app = App {
            view: View::Loading, boot: None, me: None, plan: Plan::default(), plan_job: None, toast: None,
            faq_open: debug.iter().any(|d| d == "faq"), faq_sel: 0, confirm_close: false, confirm_close_watch: false, allow_close: false, watch_tab: debug.iter().any(|d| d == "watch"), confirm_logout: false, logout_job: None,
            login_msg: None, web: None, web_failed: false, web_request: false, noext_open: false, alt_open: debug.iter().any(|d| d == "manual"), cookie_text: String::new(), manual_job: None, manual_msg: None, edge_mode: false, edge_reading: false,
            loc: 70, locations: Vec::new(), loc_job: None, days: None, days_job: None, friends: Vec::new(), friends_job: None, friends_loaded: false, zones: Vec::new(), zones_job: None, floors: Vec::new(), floors_job: None, floor_tab: None, plan_big: false, zone_sel: Vec::new(),
            day_sel: BTreeSet::new(), cur_day: None, slots: BTreeSet::new(), friend_sel: BTreeSet::new(), mode: Mode::Auto, plan_step: 0, plan_scroll_top: false, draft_job: None, draft_checks: None, submit_job: None, submit_err: None, last_dismissed: false, last: None, last_read: None,
            check_job: None, checks: None, show_log: debug.iter().any(|d| d == "log"), confirm_cancel: false, cancel_job: None, last_plan_refresh: Instant::now(),
            debug, started: Instant::now(), shot_done: false, dbg_done: [false; 5], first_frame: true, start_min: false,
            update: None, update_job: None, install_job: None,
            watch: watch_view::WatchUi::default(),
        };
        app.start_boot(&cc.egui_ctx);
        app.update_job = Some(Job::spawn(&cc.egui_ctx, update::check));
        if update::JUST_UPDATED.load(Ordering::SeqCst) { app.toast(format!("Bijgewerkt naar versie {}.", update::short(VERSION))); }
        app
    }
    fn dbg(&self, flag: &str) -> bool { self.debug.iter().any(|d| d == flag) }
    fn toast(&mut self, msg: impl Into<String>) { self.toast = Some((msg.into(), Instant::now())); }
    fn start_boot(&mut self, ctx: &Context) {
        self.view = View::Loading;
        self.boot = Some(Job::spawn(ctx, || Boot { session: backend::session() }));
        self.plan_job = Some(Job::spawn(ctx, backend::plan));
    }
    fn refresh_plan(&mut self, ctx: &Context) {
        if self.plan_job.is_none() { self.plan_job = Some(Job::spawn(ctx, backend::plan)); }
        self.last_plan_refresh = Instant::now();
    }
    fn engine_active() -> bool {
        let e = engine::snapshot();
        e.running || matches!(e.phase, "done" | "error")
    }
    /// Kiest het juiste scherm voor de huidige toestand.
    fn route(&mut self, ctx: &Context) {
        if Self::engine_active() { self.view = View::Status; return; }
        if self.me.is_none() { self.view = View::Login; return; }
        if self.plan.scheduled() { self.view = View::Status; return; }
        self.enter_plan(ctx);
    }
    fn enter_plan(&mut self, ctx: &Context) {
        // Opnieuw beginnen met plannen (na een reservatie of annuleren): bij stap 1, met je vorige keuzes.
        if self.view != View::Plan { self.plan_step = 0; self.draft_checks = None; }
        self.view = View::Plan;
        self.submit_err = None;
        if self.locations.is_empty() && self.loc_job.is_none() { self.loc_job = Some(Job::spawn(ctx, api::get_locations)); }
        if self.days.is_none() && self.days_job.is_none() { self.load_days(ctx); }
        if !self.friends_loaded && self.friends_job.is_none() { self.friends_job = Some(Job::spawn(ctx, || api::get_friends().unwrap_or_default())); }
    }
    fn load_days(&mut self, ctx: &Context) {
        let loc = self.loc;
        self.days = None;
        self.days_job = Some(Job::spawn(ctx, move || (loc, api::get_upcoming_days(loc).map_err(|e| e.msg()))));
        // De zones horen bij de locatie. Lukt het ophalen niet, dan is er gewoon geen zonekeuze.
        self.zones.clear();
        self.zones_job = Some(Job::spawn(ctx, move || (loc, api::get_zones(loc).unwrap_or_default())));
        // Het grondplan is een extraatje: lukt het niet, dan kies je gewoon uit de lijst.
        self.floors.clear();
        self.floor_tab = None;
        self.floors_job = Some(Job::spawn(ctx, move || (loc, floorplan::load(loc))));
    }
    fn after_login(&mut self, ctx: &Context, me: Me) {
        self.toast(format!("Ingelogd als {}", me.name));
        self.me = Some(me);
        self.login_msg = None;
        self.web = None;
        self.edge_mode = false;
        self.days = None;
        self.friends_loaded = false;
        self.view = View::Loading;
        self.plan_job = None;
        self.refresh_plan(ctx);
    }
    fn to_login(&mut self, msg: Option<String>) {
        self.me = None;
        self.login_msg = msg;
        self.view = View::Login;
    }

    /// Verwerkt wat er in de achtergrond klaar is.
    fn pump(&mut self, ctx: &Context) {
        if self.last_read.map(|t| t.elapsed() > Duration::from_secs(3)).unwrap_or(true) {
            self.last_read = Some(Instant::now());
            self.last = engine::last_result().filter(|l| now_ms() - l.at < 40 * 3_600_000);
        }
        if let Some(b) = take(&mut self.boot) {
            match (b.session.me, b.session.expired, b.session.error) {
                // ingelogd: het juiste scherm hangt af van de planning; die komt er zo aan
                (Some(me), _, _) => { self.me = Some(me); if self.plan_job.is_none() || Self::engine_active() { self.route(ctx); } }
                (None, true, _) => { self.to_login(Some("Je sessie is verlopen. Log opnieuw in.".into())); if Self::engine_active() { self.view = View::Status; } }
                (None, _, err) => { self.to_login(err); if Self::engine_active() { self.view = View::Status; } }
            }
        }
        if let Some(p) = take(&mut self.plan_job) {
            self.plan = p;
            if (self.view == View::Loading && self.boot.is_none()) || (self.view == View::Status && !Self::engine_active() && !self.plan.scheduled() && self.last_shown().is_none()) { self.route(ctx); }
        }
        if let Some(p) = take(&mut self.cancel_job) {
            self.plan = p;
            self.checks = None;
            self.toast("Geannuleerd.");
            self.route(ctx);
        }
        if let Some(p) = take(&mut self.logout_job) {
            self.plan = p;
            self.to_login(None);
        }
        if let Some(l) = take(&mut self.loc_job) {
            self.locations = if l.is_empty() { vec![Location { id: 70, name: "Universiteitsbibliotheek Boekentoren".into(), city: String::new(), waiting_room_sec: None }] } else { l };
        }
        if let Some((loc, d)) = take(&mut self.days_job) {
            if loc == self.loc {
                if let Ok(list) = &d {
                    self.day_sel.retain(|x| list.iter().any(|d| &d.day == x)); // dag ondertussen verdwenen
                    if let Some(n) = self.debug.iter().find_map(|d| d.strip_prefix("pick").and_then(|n| n.parse::<usize>().ok())) {
                        if self.day_sel.is_empty() { self.day_sel = list.iter().take(n).map(|d| d.day.clone()).collect(); }
                    }
                }
                self.days = Some(d);
                self.sync_day();
            }
        }
        if let Some((loc, z)) = take(&mut self.zones_job) {
            if loc == self.loc {
                self.zone_sel.retain(|id| z.iter().any(|x| x.id == *id));
                // Je voorkeur van de vorige keer (zelfde locatie) staat al klaar.
                if self.zone_sel.is_empty() {
                    if let Some(c) = engine::load_config().filter(|c| c.loc == loc) { self.zone_sel = c.zone_ids.into_iter().filter(|id| z.iter().any(|x| x.id == *id)).collect(); }
                }
                if self.dbg("zones") && self.zone_sel.is_empty() { self.zone_sel = z.iter().filter(|x| x.active_until.is_empty()).take(2).map(|x| x.id).collect(); self.zone_sel.reverse(); }
                self.zones = z;
            }
        }
        if let Some((loc, f)) = take(&mut self.floors_job) {
            if loc == self.loc { self.floors = f; }
        }
        if let Some(f) = take(&mut self.friends_job) {
            self.friends_loaded = true;
            self.friend_sel.retain(|id| f.iter().any(|x| &x.id == id));
            if self.dbg("friends") { if let Some(x) = f.first() { self.friend_sel.insert(x.id.clone()); } }
            if self.dbg("allfriends") { for x in f.iter().take(api::MAX_FRIENDS) { self.friend_sel.insert(x.id.clone()); } }
            self.friends = f;
        }
        if let Some(r) = take(&mut self.submit_job) {
            match r {
                Ok(s) => {
                    self.toast(if matches!(s, Scheduled::Task(_)) { "Gepland! Je mag het venster sluiten." } else { "Gestart." });
                    self.view = View::Status;
                    self.checks = None;
                    self.refresh_plan(ctx);
                }
                Err(e) => self.submit_err = Some(e),
            }
        }
        if let Some(r) = take(&mut self.manual_job) {
            match r {
                Ok(me) => { self.manual_msg = None; self.cookie_text.clear(); self.after_login(ctx, me); }
                Err(e) => self.manual_msg = Some(e),
            }
        }
        if let Some(mut u) = take(&mut self.update_job) {
            // Alleen voor schermafdrukken van de bovenbalk (BLOKMAP_UI=updbar): doen alsof er een nieuwe versie is.
            if self.dbg("updbar") && u.is_none() { u = Some(update::Update { tag: "v9.9".into(), version: "9.9".into() }); }
            if let (Some(u), true) = (&u, self.dbg("update")) { let u = u.clone(); self.install_job = Some(Job::spawn(ctx, move || update::install(&u))); }
            self.update = u;
        }
        if let Some(r) = take(&mut self.install_job) {
            match r {
                // De nieuwe versie start al: deze stopt.
                Ok(()) => crate::quit(),
                Err(e) => { warn(format!("update mislukt: {e}")); self.toast(e); if !update::test_server() { win::open_url(update::RELEASES_URL); } }
            }
        }
        if let Some(c) = take(&mut self.check_job) { self.checks = Some((c, Instant::now())); }
        if let Some(c) = take(&mut self.draft_job) { self.draft_checks = Some(c); }
        if self.checks.as_ref().map(|(_, t)| t.elapsed() > Duration::from_secs(600)).unwrap_or(false) { self.checks = None; }
        // Iemand anders (de test-aansturing) kan de login veranderd hebben.
        if self.view == View::Login && self.me.is_none() && self.web.is_none() && !self.edge_mode && self.manual_job.is_none() {
            if let Some(me) = api::me() { if !api::load_cookie().is_empty() { self.after_login(ctx, me); } }
        }
        // Een reservatie die elders begon (automatische start doorgegeven) meteen tonen.
        if matches!(self.view, View::Plan | View::Login) && engine::running() { self.view = View::Status; }
    }
    /// De gekozen dag waarop je de blokken kiest = de eerste gekozen dag. Verandert die, dan begint de blokkenkeuze opnieuw.
    fn sync_day(&mut self) {
        let Some(Ok(days)) = &self.days else { return };
        let first = days.iter().find(|d| self.day_sel.contains(&d.day));
        let first_day = first.map(|d| d.day.clone());
        if first_day != self.cur_day {
            self.cur_day = first_day;
            self.slots = first.map(|d| d.slots.iter().map(|s| s.id).collect()).unwrap_or_default();
        }
    }
    /// De laatste afgewerkte reservatie, als die recent is.
    fn last_shown(&self) -> Option<engine::SavedResult> {
        if self.last_dismissed { return None; }
        self.last.clone()
    }
}

impl eframe::App for App {
    fn clear_color(&self, v: &egui::Visuals) -> [f32; 4] { v.panel_fill.to_normalized_gamma_f32() }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = pal(&ctx);
        if self.first_frame {
            self.first_frame = false;
            let _ = std::fs::remove_file(Files::ui_marker());
            if let Ok(h) = raw_window_handle::HasWindowHandle::window_handle(frame) {
                if let raw_window_handle::RawWindowHandle::Win32(w) = h.as_raw() { win::set_main_hwnd(w.hwnd.get()); }
            }
            // Gestart door de taak van "Vrije plaatsen": geminimaliseerd, zonder de aandacht te stelen.
            self.start_min = backend::WATCH_START.load(Ordering::SeqCst);
        }
        // Alleen in de eerste anderhalve seconde: eframe toont het venster zelf na het eerste beeld, dus het
        // tweede beeld minimaliseert het opnieuw. Daarna blijft het venster met rust (je kan het gewoon openen).
        if self.start_min {
            if self.started.elapsed() > Duration::from_millis(1500) { self.start_min = false; }
            else { win::show_main_minimized(); ctx.request_repaint(); }
        }
        self.pump(&ctx);

        // Sluiten terwijl er een reservatie loopt of naar vrije plaatsen gekeken wordt: eerst vragen.
        if ctx.input(|i| i.viewport().close_requested()) {
            if engine::running() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.confirm_close = true;
            } else if crate::watch::needs_window() && !self.allow_close {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.confirm_close_watch = true;
            }
            // Gesloten vanuit de taakbalk terwijl het venster geminimaliseerd was: de vraag moet te zien zijn.
            if self.confirm_close || self.confirm_close_watch { ctx.send_viewport_cmd(ViewportCommand::Minimized(false)); ctx.send_viewport_cmd(ViewportCommand::Focus); }
        }

        let screen = ui.max_rect();
        ui.painter().rect_filled(screen, 0.0, p.bg);
        let bar = Rect::from_min_max(screen.min, pos2(screen.right(), screen.top() + 52.0));
        let body = Rect::from_min_max(pos2(screen.left(), bar.bottom()), screen.max);
        self.top_bar(ui, bar);

        let modal_open = self.faq_open || self.confirm_close || self.confirm_close_watch || self.confirm_logout || self.confirm_cancel || self.plan_big;
        let mut web_rect: Option<Rect> = None;
        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            ui.set_clip_rect(body);
            // Het tabblad "Vrije plaatsen" ligt over de rest, zolang je ingelogd bent.
            let shown = if self.watch_tab && self.me.is_some() && self.view != View::Login { View::Watch } else { self.view };
            match shown {
                View::Loading => { spinner_at(ui, body.center(), 34.0, p.accent, p.accent_soft); }
                View::Login => web_rect = self.view_login(ui, body),
                View::Plan => self.view_plan(ui, body),
                View::Status => self.view_status(ui),
                View::Watch => self.view_watch(ui, body),
            }
        });
        // Alleen voor de tests (BLOKMAP_UI): zelf het inlogvenster openen en zelf de keuze bevestigen.
        if self.view == View::Login && self.dbg("weblogin") && !self.dbg_done[0] && self.web.is_none() { self.dbg_done[0] = true; self.web_request = true; }
        if self.view == View::Plan && self.dbg("planbig") && !self.dbg_done[2] && !self.floors.is_empty() && self.has_zone_choice() { self.dbg_done[2] = true; self.plan_big = true; }
        if self.view == View::Plan && self.dbg("submit") && !self.dbg_done[1] && self.submit_job.is_none() && !self.extra_loading() {
            if let Some(c) = self.choice() { self.dbg_done[1] = true; self.mode = Mode::Wait; self.submit(&ctx, &c); }
        }
        // Schermafdrukken van stap 2 en 3 (BLOKMAP_UI=pickN,step2 / step3), en de test in stap 3 (check).
        if self.view == View::Plan && (self.dbg("step2") || self.dbg("step3")) && !self.dbg_done[3] && !self.extra_loading() && self.floors_job.is_none() && self.choice().is_some() {
            self.dbg_done[3] = true;
            self.go_step(if self.dbg("step3") { 2 } else { 1 });
        }
        if self.view == View::Plan && self.plan_step == 2 && self.dbg("check") && !self.dbg_done[4] && self.draft_job.is_none() {
            if let Some(c) = self.choice() { self.dbg_done[4] = true; self.start_draft_check(&ctx, &c); }
        }
        if std::mem::take(&mut self.web_request) && self.web.is_none() && self.view == View::Login {
            let area = login_view::web_area(body);
            match weblogin::WebLogin::open(&*frame, &ctx, area) {
                Ok(w) => { w.focus(); self.web = Some(w); web_rect = Some(area); }
                Err(e) => { warn(format!("ingebouwd inlogvenster: {e}")); self.web_failed = true; self.alt_open = true; }
            }
        }
        if self.view != View::Login { self.web = None; }
        // Het ingebouwde inlogvenster ligt als echt Windows-venster boven de app: plaatsen en tonen/verbergen.
        let mut login_done: Option<Result<Me, String>> = None;
        let mut web_error: Option<String> = None;
        if let Some(w) = self.web.as_mut() {
            w.place(&ctx, web_rect.filter(|_| !modal_open));
            match w.poll(&ctx) {
                weblogin::Outcome::Pending => {}
                weblogin::Outcome::Done(me) => login_done = Some(Ok(me)),
                weblogin::Outcome::Failed(e) => web_error = Some(e),
            }
        }
        if let Some(Ok(me)) = login_done { self.after_login(&ctx, me); }
        if let Some(e) = web_error { self.web = None; self.login_msg = Some(e); }

        self.overlays(&ctx);
        self.debug_shot(&ctx);
        if self.view == View::Status { ctx.request_repaint_after(Duration::from_millis(200)); }
        // Het stipje bij "Vrije plaatsen" volgt de watcher.
        if self.me.is_some() { ctx.request_repaint_after(Duration::from_secs(1)); }
    }
}

impl App {
    /// Bovenbalk: logo, de tabbladen, en rechts je account, bijwerken, uitleg, thema en GitHub.
    /// Is het venster smal, dan vallen eerst je naam (blijft als tooltip op het rondje), dan de naam van de app
    /// en dan het versienummer op de knop "Bijwerken" weg.
    fn top_bar(&mut self, ui: &mut Ui, bar: Rect) {
        let ctx = ui.ctx().clone();
        let p = pal(&ctx);
        ui.painter().rect_filled(bar, 0.0, p.surface);
        ui.painter().line_segment([bar.left_bottom(), bar.right_bottom()], Stroke::new(1.0, p.line));
        let inner = bar.shrink2(vec2(16.0, 0.0));
        let tw = |s: &str, font: egui::FontId| ui.painter().layout_no_wrap(s.to_owned(), font, Color32::PLACEHOLDER).size().x;
        let btn_w = |s: &str| tw(s, sb(13.5)) + 24.0;
        let me = self.me.clone().filter(|_| self.view != View::Login);
        let tabs = me.is_some();
        // stipjes: er wordt gekeken naar vrije plaatsen / er loopt een reservatie terwijl je het andere tabblad bekijkt
        let dots = [engine::running() && self.watch_tab, crate::watch::running()];
        let seg_w = if tabs { btn_w("Reserveren") + btn_w("Vrije plaatsen") + 135.0 + dots.iter().filter(|d| **d).count() as f32 * 12.0 } else { 0.0 };
        let (gap, gap_r) = (12.0, 4.0);
        // vaste delen
        let left = 26.0 + if tabs { gap + 8.0 + seg_w } else { 0.0 };
        let mut right = 32.0 * 2.0 + btn_w("Hoe werkt het?") + gap_r * 3.0;
        if let Some(_) = &me { right += 24.0 + btn_w("Uitloggen") + gap_r * 2.0 + 14.0; }
        let upd_full = self.update.as_ref().map(|u| format!("Bijwerken naar {}", u.version));
        if self.update.is_some() { right += btn_w("Bijwerken") + gap_r; }
        let mut room = inner.width() - left - right - 24.0;
        // wat er nog bij kan, in volgorde van belang
        let app_w = tw("Blokmap Reserveren", sb(14.5)) + 10.0;
        let show_app = room >= app_w;
        if show_app { room -= app_w; }
        let name_w = me.as_ref().map(|m| tw(&m.name, f(13.5)) + 8.0).unwrap_or(0.0);
        let show_name = me.is_some() && room >= name_w;
        if show_name { room -= name_w; }
        let show_upd_full = upd_full.as_ref().is_some_and(|l| room >= btn_w(l) - btn_w("Bijwerken"));

        ui.scope_builder(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let (r, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
            ui.painter().rect_filled(r, R, p.accent);
            icon(ui.painter(), r.shrink(5.0), Icon::Target, on_accent(&p), 1.6);
            if show_app { text(ui, "Blokmap Reserveren", sb(14.5), p.text); }
            if tabs {
                ui.add_space(8.0);
                if let Some(i) = segmented(ui, &["Reserveren", "Vrije plaatsen"], self.watch_tab as usize, &dots) { self.watch_tab = i == 1; }
                if let Some(user) = &me { crate::guard::control(ui, &user.id); }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = gap_r;
                if icon_button(ui, Icon::GitHub, "Broncode en nieuwe versies op GitHub").clicked() { win::open_url("https://github.com/isaacvandevelde/blokmap-snipe"); }
                let dark = ctx.theme() == Theme::Dark;
                if icon_button(ui, if dark { Icon::Sun } else { Icon::Moon }, if dark { "Licht thema" } else { "Donker thema" }).clicked() {
                    let next = if dark { Theme::Light } else { Theme::Dark };
                    ctx.set_theme(next);
                    set_setting("theme", serde_json::json!(if dark { "light" } else { "dark" }));
                }
                if button(ui, "Hoe werkt het?", Btn::Ghost, false, true).clicked() { self.faq_open = true; }
                if let Some(u) = self.update.clone() {
                    let busy = self.install_job.is_some();
                    let label = if busy { "Bijwerken…".to_string() } else if show_upd_full { format!("Bijwerken naar {}", u.version) } else { "Bijwerken".to_string() };
                    let tip = format!("Versie {} downloaden van GitHub, controleren en op dezelfde plaats starten. Je login, instellingen en planning blijven.", u.version);
                    if button(ui, &label, Btn::Ghost, false, !busy).on_hover_text(tip).clicked() {
                        if engine::running() { self.toast("Er loopt een reservatie. Werk bij als ze klaar is."); }
                        else { self.install_job = Some(Job::spawn(ui.ctx(), move || update::install(&u))); }
                    }
                }
                if let Some(me) = &me {
                    ui.add_space(10.0);
                    if button(ui, "Uitloggen", Btn::Ghost, false, true).clicked() {
                        if engine::running() { self.toast("Er loopt een reservatie."); }
                        else if self.plan.scheduled() { self.confirm_logout = true; }
                        else { self.do_logout(ui.ctx()); }
                    }
                    if show_name { text(ui, &me.name, f(13.5), p.text); }
                    ui.add_space(4.0);
                    avatar(ui, &me.name, 24.0).on_hover_text(format!("Ingelogd als {}", me.name));
                }
            });
        });
    }
    fn do_logout(&mut self, ctx: &Context) {
        if let Err(e) = backend::logout() { self.toast(e); return; }
        weblogin::forget_profile();
        self.me = None;
        self.logout_job = Some(Job::spawn(ctx, backend::plan));
    }

    fn overlays(&mut self, ctx: &Context) {
        let p = pal(ctx);
        if self.faq_open { faq::show(ctx, &mut self.faq_open, &mut self.faq_sel, self.update.as_ref().map(|u| u.version.as_str())); }
        if self.plan_big { if self.view == View::Plan { self.plan_modal(ctx); } else { self.plan_big = false; } }
        if self.confirm_close {
            let mut choice = 0;
            confirm(ctx, "close", "Er loopt een reservatie", "Sluit je de app nu, dan wordt er **niets gereserveerd**. Je mag het venster wel minimaliseren: de app werkt dan gewoon verder.", "Minimaliseren", "Toch sluiten", &mut choice);
            match choice {
                1 => { self.confirm_close = false; ctx.send_viewport_cmd(ViewportCommand::Minimized(true)); }
                2 => { self.confirm_close = false; engine::cancel(); log("venster gesloten terwijl er een reservatie liep — gestopt"); std::thread::spawn(|| { sleep_ms(600); crate::quit_by_user(); }); }
                3 => self.confirm_close = false,
                _ => {}
            }
        }
        if self.confirm_close_watch {
            let mut choice = 0;
            confirm(ctx, "close-watch", "Er wordt nog gekeken naar vrije plaatsen", "Sluit je de app, dan **stopt het kijken** en krijg je geen melding als er een plaats vrijkomt. Minimaliseren mag wel: de app kijkt dan gewoon verder.", "Minimaliseren", "Toch sluiten", &mut choice);
            match choice {
                1 => { self.confirm_close_watch = false; ctx.send_viewport_cmd(ViewportCommand::Minimized(true)); }
                2 => { self.confirm_close_watch = false; self.allow_close = true; log("venster gesloten terwijl er naar vrije plaatsen gekeken werd"); ctx.send_viewport_cmd(ViewportCommand::Close); }
                3 => self.confirm_close_watch = false,
                _ => {}
            }
        }
        if self.confirm_logout {
            let mut choice = 0;
            confirm(ctx, "logout", "Uitloggen?", "Je hebt een reservatie gepland. Als je uitlogt, kan de app die **niet** maken tot je opnieuw inlogt.", "Ingelogd blijven", "Toch uitloggen", &mut choice);
            match choice {
                1 | 3 => self.confirm_logout = false,
                2 => { self.confirm_logout = false; self.do_logout(ctx); }
                _ => {}
            }
        }
        if self.confirm_cancel {
            let mut choice = 0;
            confirm(ctx, "cancel", "Planning annuleren?", "Er wordt dan **niets gereserveerd**. Je kan daarna opnieuw plannen.", "Planning houden", "Annuleren", &mut choice);
            match choice {
                1 | 3 => self.confirm_cancel = false,
                2 => {
                    self.confirm_cancel = false;
                    self.cancel_job = Some(Job::spawn(ctx, || { backend::cancel_plan(); sleep_ms(300); backend::plan() }));
                }
                _ => {}
            }
        }
        if let Some((msg, at)) = self.toast.clone() {
            let age = at.elapsed().as_secs_f32();
            if age > 4.0 { self.toast = None; } else {
                let alpha = ((4.0 - age) / 0.35).clamp(0.0, 1.0) * (age / 0.18).clamp(0.0, 1.0);
                let screen = ctx.content_rect();
                egui::Area::new(egui::Id::unique("toast")).order(egui::Order::Tooltip).fixed_pos(pos2(screen.center().x, screen.bottom() - 34.0)).pivot(egui::Align2::CENTER_BOTTOM).interactable(false).show(ctx, |ui| {
                    ui.set_opacity(alpha);
                    egui::Frame::new().fill(p.accent).corner_radius(egui::CornerRadius::same(R as u8)).inner_margin(egui::Margin::symmetric(14, 9)).show(ui, |ui| {
                        text(ui, &msg, sb(13.5), on_accent(&p));
                    });
                });
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }
    }

    /// Schermafdruk voor het nakijken van de schermen: BLOKMAP_SHOT=<bestand.png> (+ BLOKMAP_SHOT_MS).
    fn debug_shot(&mut self, ctx: &Context) {
        let Some(path) = env("BLOKMAP_SHOT") else { return };
        if self.dbg("check") && self.view == View::Status && self.check_job.is_none() && self.checks.is_none() { self.check_job = Some(Job::spawn(ctx, backend::check)); }
        let wait = env("BLOKMAP_SHOT_MS").and_then(|s| s.parse::<u64>().ok()).unwrap_or(3500);
        ctx.request_repaint_after(Duration::from_millis(100));
        if self.shot_done || self.started.elapsed() < Duration::from_millis(wait) { return; }
        self.shot_done = true;
        ctx.send_viewport_cmd(ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
            let (w, h) = (img.width() as u32, img.height() as u32);
            let bytes: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
            if let Ok(file) = std::fs::File::create(&path) {
                let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                if let Ok(mut wr) = enc.write_header() { let _ = wr.write_image_data(&bytes); }
            }
            std::thread::spawn(|| { sleep_ms(200); crate::quit(); });
        })));
    }
}

/// Scrollende pagina met één gecentreerde kolom.
fn page<R>(ui: &mut Ui, max_w: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let w = (ui.available_width() - 44.0).min(max_w);
        ui.add_space(26.0);
        let r = centered(ui, w, add);
        ui.add_space(30.0);
        r
    }).inner
}

/// Vraagvenster met twee knoppen. `choice`: 1 = veilige keuze, 2 = de ingrijpende keuze, 3 = weggeklikt.
fn confirm(ctx: &Context, id: &str, title: &str, body: &str, safe: &str, danger: &str, choice: &mut i32) {
    let p = pal(ctx);
    let r = egui::Modal::new(egui::Id::unique(("confirm", id)))
        .backdrop_color(Color32::from_black_alpha(if p.dark { 150 } else { 90 }))
        .frame(egui::Frame::new().fill(p.surface).stroke(Stroke::new(1.0, p.line)).corner_radius(egui::CornerRadius::same(R_MODAL)).inner_margin(egui::Margin::same(24)).shadow(float_shadow(&p)))
        .show(ctx, |ui| {
            ui.set_width(420.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            text(ui, title, bold(17.0), p.text);
            para(ui, body, 14.0, p.muted);
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, safe, Btn::Primary, false, true).clicked() { *choice = 1; }
                if button(ui, danger, Btn::Danger, false, true).clicked() { *choice = 2; }
            });
        });
    if r.should_close() && *choice == 0 { *choice = 3; }
}

fn load_icon() -> egui::IconData {
    let mut out = egui::IconData::default();
    let dec = png::Decoder::new(std::io::Cursor::new(&include_bytes!("../../assets/icon.png")[..]));
    if let Ok(mut reader) = dec.read_info() {
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
        if let Ok(info) = reader.next_frame(&mut buf) {
            if info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight {
                buf.truncate(info.buffer_size());
                out = egui::IconData { rgba: buf, width: info.width, height: info.height };
            }
        }
    }
    out
}

/// Opent het venster en blijft tot het dicht is. Lukt het venster niet, dan komt deze functie gewoon terug.
pub fn run() {
    // Liep de app bij een vorige automatische start vast tijdens het openen van het venster, dan nu zonder venster.
    let auto = AUTO.load(Ordering::SeqCst);
    if auto && Files::ui_marker().exists() {
        warn("het venster gaf vorige keer problemen — de reservatie loopt nu zonder venster");
        return;
    }
    let _ = std::fs::write(Files::ui_marker(), "");
    weblogin::cleanup_leftovers();
    let viewport = egui::ViewportBuilder::default()
        .with_title("Blokmap Reserveren")
        .with_inner_size(env("BLOKMAP_SIZE").and_then(|s| { let (w, h) = s.split_once('x')?; Some([w.parse::<f32>().ok()?, h.parse::<f32>().ok()?]) }).unwrap_or([1080.0, 760.0]))
        .with_min_inner_size([760.0, 520.0])
        .with_icon(load_icon())
        // Gestart door de taak van "Vrije plaatsen": niet naar voren springen. De eerste beelden minimaliseren
        // het venster (`win::show_main_minimized`).
        .with_active(!backend::WATCH_START.load(Ordering::SeqCst));
    let mut options = eframe::NativeOptions { viewport, centered: true, ..Default::default() };
    // Een zuinige grafische kaart volstaat ruim; zo blijft een laptop koel terwijl het venster urenlang open staat.
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(s) = &mut options.wgpu_options.wgpu_setup { s.power_preference = eframe::wgpu::PowerPreference::LowPower; }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| eframe::run_native("Blokmap Reserveren", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))));
    ALIVE.store(false, Ordering::SeqCst);
    *lock(&CTX) = None;
    let _ = std::fs::remove_file(Files::ui_marker());
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            error(format!("het venster kon niet openen: {e}"));
            if !engine::running() { win::message_box(&format!("Het venster van Blokmap Reserveren kon niet openen.\n\n{e}"), true); }
        }
        Err(_) => error("het venster is onverwacht gestopt"),
    }
}
