//! Vrije plaatsen: volgt gekozen blokken die volzet zijn en meldt het (of reserveert meteen) zodra er een plaats vrijkomt.
//!
//! Lezen gebeurt met de openbare, alleen-lezen openingsuren met `stats` (zie `api`). In de stand "alleen melden"
//! wordt er nooit iets aangevraagd; er wordt ook nooit een reservatie gemaakt om te "proberen" of er plaats is.
//!
//! Dit bestand is het contract tussen de motor van de watcher en het venster (`ui/watch_view.rs`) en de
//! aansturing van buitenaf (`backend::dispatch`, `/api/watch/...`). De types en de handtekeningen van de
//! functies liggen vast; alleen de inhoud van de functies verandert.
use crate::api::{self, is_active, is_waiting, r_state, SlotStats};
use crate::engine::CfgDay;
use crate::util::*;
use crate::win;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// ───────────────────────── keuze (vrije-plaatsen.json) ─────────────────────────
/// Wat de gebruiker wil volgen.
#[derive(Clone, Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchCfg {
    pub loc: i64,
    pub loc_name: String,
    /// De gevolgde blokken per dag. Alleen deze blokken worden ooit aangevraagd (en alleen met `auto_book`).
    pub days: Vec<CfgDay>,
    /// Kijkvenster (ms sinds 1970): de app kijkt van `from_ms` tot `until_ms`. Ligt `from_ms` in het verleden, dan begint ze meteen.
    pub from_ms: i64,
    pub until_ms: i64,
    /// "Meteen reserveren": zodra er een plaats vrij is, vraagt de app ze aan. Uit = alleen melden.
    pub auto_book: bool,
    /// Voorkeur voor zones bij "Meteen reserveren", in volgorde (leeg = elke zone is goed).
    pub zone_ids: Vec<i64>,
    pub zone_names: Vec<String>,
    pub saved_at: i64,
}
impl WatchCfg {
    pub fn slot_count(&self) -> usize { self.days.iter().map(|d| d.slot_ids.len()).sum() }
}

// ───────────────────────── wat je kan volgen ─────────────────────────
/// Een blok dat je kan volgen, met de bezetting van nu.
#[derive(Clone, Serialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OptSlot {
    pub id: i64,
    /// "09:00"
    pub start: String,
    pub end: String,
    /// Begin en einde van het blok (ms sinds 1970).
    pub starts_at: i64,
    pub ends_at: i64,
    /// Reserveerbare plaatsen en hoeveel er nu vrij zijn. `None` = Blokmap gaf geen cijfers.
    pub seats: Option<i64>,
    pub free: Option<i64>,
    /// Je hebt voor dit blok zelf al een reservatie (dan valt er niets te volgen).
    pub mine: bool,
}
impl OptSlot {
    pub fn label(&self) -> String { format!("{}–{}", self.start, self.end) }
    pub fn full(&self) -> bool { self.free == Some(0) }
}
#[derive(Clone, Serialize, Debug, Default, PartialEq)]
pub struct OptDay { pub day: String, pub slots: Vec<OptSlot> }

/// De dagen en blokken die je nu kan volgen: de reservatie is al open en het blok is nog niet voorbij
/// (vandaag telt dus mee). Doet netwerkoproepen: aanroepen vanuit een achtergrondtaak, niet vanuit het venster zelf.
pub fn options(loc: i64) -> Res<Vec<OptDay>> {
    if loc <= 0 { return other("Kies eerst een bibliotheek."); }
    let today = today_bxl();
    let now = now_ms();
    let wk = monday_of(&today);
    let mut by_id: HashMap<i64, SlotStats> = HashMap::new();
    let (mut any, mut last_err) = (false, None::<Fail>);
    for w in [wk.clone(), add_days(&wk, 7), add_days(&wk, 14)] {
        match api::opening_times_stats(loc, &w) {
            Ok(api::StatsResp { slots: Some(list), .. }) => { any = true; for o in list { by_id.insert(o.id, o); } }
            Ok(r) => last_err = Some(Fail::Other(format!("openingsuren ophalen mislukt (HTTP {})", r.status))),
            Err(e) => last_err = Some(e),
        }
    }
    if !any { return Err(last_err.unwrap_or_else(|| Fail::Other("openingsuren ophalen mislukt".into()))); }
    let open: Vec<SlotStats> = by_id.into_values()
        .filter(|o| o.day >= today && o.reservable_from.map(|r| r <= now).unwrap_or(false) && o.ends_at.map(|e| e > now).unwrap_or(false))
        .collect();
    let mut by_day: BTreeMap<String, Vec<SlotStats>> = BTreeMap::new();
    for o in open { by_day.entry(o.day.clone()).or_default().push(o); }
    // Wat je zelf al hebt (lukt dat niet, dan gewoon niets aangeduid).
    let days: Vec<String> = by_day.keys().cloned().collect();
    let mine = if days.is_empty() { HashSet::new() } else { own_active(&days).unwrap_or_default() };
    Ok(by_day.into_iter().map(|(day, mut list)| {
        list.sort_by_key(|o| (o.starts_at.unwrap_or(0), o.id));
        let slots = list.iter().map(|o| OptSlot {
            id: o.id, start: o.start(), end: o.end(), starts_at: o.starts_at.unwrap_or(0), ends_at: o.ends_at.unwrap_or(0),
            seats: o.seats, free: o.free, mine: mine.contains(&o.id),
        }).collect();
        OptDay { day, slots }
    }).collect())
}

/// De blokken waarvoor je zelf een lopende reservatie hebt, op deze dagen. None = niet ingelogd of niet kunnen nakijken.
fn own_active(days: &[String]) -> Option<HashSet<i64>> {
    let id = me_id()?;
    let list = api::my_reservations_days(&id, days).ok()?;
    Some(list.iter().filter(|x| is_active(r_state(x))).filter_map(api::r_slot).collect())
}
/// Je profiel-id als je ingelogd bent.
fn me_id() -> Option<String> {
    if api::load_cookie().is_empty() { return None; }
    api::me().or_else(|| api::get_me().ok()).map(|m| m.id)
}

// ───────────────────────── toestand ─────────────────────────
/// Eén gevolgd blok.
#[derive(Clone, Serialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct WatchedSlot {
    pub id: i64,
    pub day: String,
    /// "09:00–10:30"
    pub label: String,
    pub starts_at: i64,
    pub ends_at: i64,
    pub seats: Option<i64>,
    pub free: Option<i64>,
    /// "watching"  volzet (of nog geen cijfers), de app kijkt
    /// "free"      er is een plaats vrij en dat is gemeld (alleen melden)
    /// "booking"   de aanvraag is verstuurd, wacht op de uitslag
    /// "booked"    gereserveerd door de app
    /// "mine"      je had hier zelf al een reservatie: overgeslagen
    /// "failed"    reserveren lukte niet en opnieuw proberen heeft geen zin (zie `detail`)
    /// "ended"     het blok is voorbij
    pub status: &'static str,
    /// Bij "booked": zone en plaats ("Tafel C · plaats 4"). Bij "failed": waarom.
    pub detail: String,
}
/// Iets dat de watcher deed of zag, voor de lijst "Wat gebeurde er?".
#[derive(Clone, Serialize, Debug, Default)]
pub struct WatchEvent {
    pub at: i64,
    /// "free" | "booked" | "failed" | "info"
    pub kind: &'static str,
    pub text: String,
}
#[derive(Clone, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WatchState {
    /// De watcher loopt (wacht op het kijkvenster of kijkt).
    pub running: bool,
    /// "idle"      niets ingesteld
    /// "waiting"   ingesteld, het kijkvenster is nog niet begonnen
    /// "watching"  binnen het kijkvenster: de app kijkt
    /// "done"      gestopt uit zichzelf: kijkvenster voorbij of geen blok meer te volgen
    pub phase: &'static str,
    pub cfg: Option<WatchCfg>,
    pub slots: Vec<WatchedSlot>,
    pub last_check: Option<i64>,
    pub next_check: Option<i64>,
    pub checks: u64,
    /// De app kijkt nu vaker, rond een moment waarop gemiste reservaties vervallen.
    pub burst: bool,
    /// Het volgende moment waarop gemiste reservaties vervallen (start van een blok + de inchecktijd van de zone).
    pub next_release: Option<i64>,
    /// De laatste voorbijgaande fout (geen verbinding, te veel oproepen); de app probeert vanzelf opnieuw.
    pub error: Option<String>,
    /// Begint het kijkvenster later, dan start Windows de app zelf op dit moment (None = geen taak gepland).
    pub task_at: Option<i64>,
    /// De laatste gebeurtenissen, oudste eerst (hoogstens 50).
    pub events: Vec<WatchEvent>,
}
impl WatchState {
    const fn idle() -> Self {
        WatchState { running: false, phase: "idle", cfg: None, slots: Vec::new(), last_check: None, next_check: None, checks: 0, burst: false, next_release: None, error: None, task_at: None, events: Vec::new() }
    }
}
static STATE: Mutex<WatchState> = Mutex::new(WatchState::idle());

/// Momentopname voor het venster. Blokkeert niet.
pub fn snapshot() -> WatchState { lock(&STATE).clone() }
pub fn running() -> bool { lock(&STATE).running }
/// Heeft de watcher het open venster nodig? Ja zolang hij kijkt, of wacht zonder dat Windows de app zelf start.
/// (Wacht hij op een geplande start, dan mag de app dicht.)
pub fn needs_window() -> bool {
    let s = lock(&STATE);
    s.running && (s.phase != "waiting" || s.task_at.is_none())
}

/// De bewaarde keuze (ook als de watcher niet loopt), om het scherm mee voor in te vullen.
pub fn load_cfg() -> Option<WatchCfg> {
    serde_json::from_value(read_json(&Files::watch())?).ok()
}

/// Bewaart de keuze en start de watcher. Begint het kijkvenster later, dan wacht de watcher daarop en plant hij
/// een Windows-taak die de app op dat moment zelf start (`--watch`). Vervangt een watcher die al loopt.
/// Kan even duren (netwerk, Windows-taak): aanroepen vanuit een achtergrondtaak.
/// Fout (in het Nederlands, om te tonen) als de keuze niet klopt: geen blokken, kijkvenster voorbij,
/// "Meteen reserveren" zonder login, …
pub fn start(cfg: WatchCfg) -> Result<(), String> {
    let _g = lock(&CONTROL);
    let mut cfg = normalize(cfg)?;
    if cfg.auto_book {
        if api::load_cookie().is_empty() { return Err("Log eerst in om meteen te laten reserveren.".into()); }
        if api::me().is_none() {
            match api::get_me() {
                Ok(_) => {}
                Err(e) if e.is_expired() => return Err("Je sessie is verlopen. Log opnieuw in om meteen te laten reserveren.".into()),
                Err(e) => return Err(format!("Geen verbinding met Blokmap ({}). Probeer zo meteen opnieuw.", e.msg())),
            }
        }
    }
    cfg.saved_at = now_ms();
    let prev_task = halt() || load_saved().map(|s| s.task_at.is_some()).unwrap_or(false);
    // Een Windows-taak alleen als het kijkvenster echt later begint (anders wacht de open app gewoon zelf).
    let mut task_at = None;
    let mut task_err = None;
    if cfg.from_ms > now_ms() + 2 * 60_000 {
        match win::schedule_watch(cfg.from_ms) {
            Ok(_) => task_at = Some(cfg.from_ms.max(now_ms() + 45_000)),
            Err(e) => { warn(format!("vrije plaatsen: {}", e.msg())); task_err = Some(format!("{} Laat de app open, dan begint ze zelf.", e.msg())); }
        }
    } else if prev_task {
        win::unschedule_watch();
    }
    save_file(&cfg, true, task_at).map_err(|e| format!("Je keuze bewaren mislukte ({e})"))?;
    log(format!(
        "vrije plaatsen: {} blok(ken) volgen in {} van {} tot {}{}",
        cfg.slot_count(), cfg.loc_name, fmt_when_short(cfg.from_ms.max(now_ms())), fmt_when_short(cfg.until_ms),
        if cfg.auto_book { " — meteen reserveren" } else { " — alleen melden" }
    ));
    spawn(cfg, task_at, task_err);
    Ok(())
}

/// Stopt de watcher, vergeet dat hij moest lopen en haalt de Windows-taak weg. De keuze zelf blijft bewaard.
/// Kan even duren (Windows-taak): aanroepen vanuit een achtergrondtaak.
pub fn stop() {
    let _g = lock(&CONTROL);
    let was = running();
    let had_task = halt();
    if let Some(mut saved) = load_saved() {
        let task = had_task || saved.task_at.is_some();
        saved.active = false;
        saved.task_at = None;
        let _ = write_saved(&saved);
        if task { win::unschedule_watch(); }
    } else if had_task {
        win::unschedule_watch();
    }
    if was { log("vrije plaatsen: gestopt"); }
}

/// Bij het starten van de app (en bij `--watch`): loopt er volgens de bewaarde keuze nog een kijkvenster,
/// dan gaat de watcher verder. Geeft terug of hij nu loopt.
pub fn resume() -> bool {
    let _g = lock(&CONTROL);
    if running() { return true; }
    let Some(mut saved) = load_saved() else { return false };
    if !saved.active { return false; }
    let cfg = match normalize(saved.cfg.clone()) {
        Ok(c) => c,
        Err(_) => { saved.active = false; let _ = write_saved(&saved); return false; }
    };
    log(format!("vrije plaatsen: het kijkvenster gaat verder ({} blok(ken), tot {})", cfg.slot_count(), fmt_when_short(cfg.until_ms)));
    spawn(cfg, saved.task_at, None);
    true
}

// ───────────────────────── bewaren ─────────────────────────
/// Het bestand: de keuze zelf (zoals `load_cfg` ze leest) + of de watcher moet lopen + de geplande start.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
struct Saved {
    #[serde(flatten)]
    cfg: WatchCfg,
    active: bool,
    task_at: Option<i64>,
}
fn load_saved() -> Option<Saved> { serde_json::from_value(read_json(&Files::watch())?).ok() }
fn write_saved(s: &Saved) -> std::io::Result<()> {
    let txt = serde_json::to_string_pretty(s).map_err(std::io::Error::other)?;
    write_atomic(&Files::watch(), &txt)
}
fn save_file(cfg: &WatchCfg, active: bool, task_at: Option<i64>) -> std::io::Result<()> {
    write_saved(&Saved { cfg: cfg.clone(), active, task_at })
}
/// Na afloop (kijkvenster voorbij, niets meer te volgen): niet opnieuw starten bij de volgende start van de app.
fn mark_inactive() {
    let Some(mut s) = load_saved() else { return };
    s.active = false;
    if s.task_at.is_some() && !started_by_task() { win::unschedule_watch(); s.task_at = None; }
    let _ = write_saved(&s);
}
/// Deze app werd gestart door de Windows-taak van "Vrije plaatsen" (`--watch`).
fn started_by_task() -> bool { crate::backend::WATCH_START.load(Ordering::SeqCst) }

/// Controleert de keuze en ruimt ze op (dagen gesorteerd, geen dubbels, geen lege dagen).
fn normalize(mut cfg: WatchCfg) -> Result<WatchCfg, String> {
    if cfg.loc <= 0 { return Err("Kies eerst een bibliotheek.".into()); }
    let today = today_bxl();
    let mut days: BTreeMap<String, CfgDay> = BTreeMap::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for d in &cfg.days {
        if parse_day(&d.day).is_none() { return Err("Een van de gekozen dagen klopt niet. Kies opnieuw.".into()); }
        if d.day < today { return Err("Een van de gekozen dagen is al voorbij.".into()); }
        let e = days.entry(d.day.clone()).or_insert_with(|| CfgDay { day: d.day.clone(), ..Default::default() });
        for (i, id) in d.slot_ids.iter().enumerate() {
            if *id <= 0 || !seen.insert(*id) { continue; }
            e.slot_ids.push(*id);
            e.slot_labels.push(d.slot_labels.get(i).cloned().unwrap_or_default());
        }
    }
    cfg.days = days.into_values().filter(|d| !d.slot_ids.is_empty()).collect();
    if cfg.slot_count() == 0 { return Err("Kies minstens één blok.".into()); }
    if cfg.until_ms <= now_ms() || cfg.until_ms <= cfg.from_ms { return Err("Het kijkvenster is al voorbij.".into()); }
    if cfg.zone_ids.len() > api::MAX_ZONE_PREFS { cfg.zone_ids.truncate(api::MAX_ZONE_PREFS); cfg.zone_names.truncate(api::MAX_ZONE_PREFS); }
    Ok(cfg)
}

// ───────────────────────── de draad ─────────────────────────
/// Eén start/stop/resume tegelijk.
static CONTROL: Mutex<()> = Mutex::new(());
/// Elke start verhoogt dit nummer; een oudere draad schrijft daarna niets meer in de toestand.
static GEN: AtomicU64 = AtomicU64::new(0);
static CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// Stopt een lopende draad en zet de toestand op "niets ingesteld". Geeft terug of er een Windows-taak gepland was.
fn halt() -> bool {
    let mut s = lock(&STATE);
    GEN.fetch_add(1, Ordering::SeqCst);
    if let Some(c) = lock(&CANCEL).take() { c.store(true, Ordering::SeqCst); }
    let had = s.task_at.is_some();
    *s = WatchState::idle();
    had
}
fn spawn(cfg: WatchCfg, task_at: Option<i64>, task_err: Option<String>) {
    let cancel = Arc::new(AtomicBool::new(false));
    let gen = {
        let mut s = lock(&STATE);
        let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(c) = lock(&CANCEL).replace(cancel.clone()) { c.store(true, Ordering::SeqCst); }
        *s = WatchState::idle();
        s.running = true;
        s.phase = if cfg.from_ms > now_ms() { "waiting" } else { "watching" };
        s.task_at = task_at;
        s.error = task_err;
        s.slots = initial_slots(&cfg);
        s.cfg = Some(cfg.clone());
        push_event(&mut s, "info", if cfg.from_ms > now_ms() { format!("Ingesteld. De app begint te kijken op {}.", fmt_when(cfg.from_ms)) } else { "De app kijkt nu of er plaatsen vrijkomen.".to_string() });
        gen
    };
    let c2 = cancel.clone();
    let res = std::thread::Builder::new().name("vrije-plaatsen".into()).spawn(move || {
        let mut w = Watcher::new(cfg, gen, c2);
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.run()));
        if out.is_err() {
            error("vrije plaatsen: interne fout — de watcher is gestopt");
            w.finish("De watcher stopte door een interne fout. Start hem opnieuw.");
        }
    });
    if res.is_err() {
        cancel.store(true, Ordering::SeqCst);
        let mut s = lock(&STATE);
        if GEN.load(Ordering::SeqCst) == gen { s.running = false; s.phase = "idle"; s.error = Some("De watcher kon niet starten.".into()); }
    }
}
fn initial_slots(cfg: &WatchCfg) -> Vec<WatchedSlot> {
    cfg.days.iter().flat_map(|d| d.slot_ids.iter().enumerate().map(move |(i, id)| WatchedSlot {
        id: *id, day: d.day.clone(), label: d.slot_labels.get(i).cloned().unwrap_or_default(), status: "watching", ..Default::default()
    })).collect()
}
const MAX_EVENTS: usize = 50;
fn push_event(s: &mut WatchState, kind: &'static str, text: impl Into<String>) {
    s.events.push(WatchEvent { at: now_ms(), kind, text: text.into() });
    let n = s.events.len();
    if n > MAX_EVENTS { s.events.drain(..n - MAX_EVENTS); }
}

// ───────────────────────── ritme ─────────────────────────
const NORMAL_MS: i64 = 60_000;
const NORMAL_JITTER_MS: i64 = 5_000;
const BURST_MS: i64 = 10_000;
const BURST_JITTER_MS: i64 = 2_000;
/// Vaker kijken van 1 min voor tot 6 min na het moment waarop gemiste reservaties vervallen.
const BURST_BEFORE_MS: i64 = 60_000;
const BURST_AFTER_MS: i64 = 6 * 60_000;
const MAX_BACKOFF_MS: i64 = 10 * 60_000;
/// Zoveel aanvragen hoogstens per blok: de app mag Blokmap nooit bestoken.
const MAX_ATTEMPTS: u32 = 5;
/// Zo lang volgt de app een aanvaarde aanvraag meteen op; daarna bij elke volgende kijkbeurt.
const FOLLOW_MS: i64 = 90_000;
/// Inchecktijd als de zones niet op te halen zijn: de gangbare waarden bij Blokmap.
const DEFAULT_SCAN_SEC: [i64; 2] = [1200, 1800];

/// BLOKMAP_WATCH_POLL_MS (tests): vaste tussentijd, voor gewoon en vaker kijken.
fn poll_override() -> Option<i64> { env("BLOKMAP_WATCH_POLL_MS").and_then(|s| s.parse::<i64>().ok()).filter(|n| *n > 0).map(|n| n.max(200)) }
fn jitter(max: i64) -> i64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_i64(now_ms());
    (h.finish() % (2 * max as u64 + 1)) as i64 - max
}
/// De momenten waarop gemiste reservaties vervallen: start van elk blok op een gevolgde dag dat ten laatste
/// begint met het laatste gevolgde blok van die dag, plus de inchecktijd van elke zone.
pub(crate) fn release_moments(watched: &[(String, i64)], all: &[(String, i64)], scans_sec: &[i64]) -> Vec<i64> {
    let mut last: HashMap<&str, i64> = HashMap::new();
    for (d, st) in watched { let e = last.entry(d.as_str()).or_insert(*st); if *st > *e { *e = *st; } }
    let mut out: BTreeSet<i64> = BTreeSet::new();
    for (d, st) in all {
        let Some(l) = last.get(d.as_str()) else { continue };
        if *st <= 0 || st > l { continue; }
        for sc in scans_sec { out.insert(st + sc * 1000); }
    }
    out.into_iter().collect()
}
/// (vaker kijken nu?, volgend vervalmoment)
pub(crate) fn burst_at(releases: &[i64], now: i64) -> (bool, Option<i64>) {
    let burst = releases.iter().any(|r| now >= r - BURST_BEFORE_MS && now <= r + BURST_AFTER_MS);
    (burst, releases.iter().copied().filter(|r| *r > now).min())
}
/// Volgende wachttijd na een fout: verdubbelen (max. 10 min); bij 429 minstens Retry-After en 60 s.
pub(crate) fn next_backoff(prev: i64, base: i64, retry_after_ms: Option<i64>) -> i64 {
    match retry_after_ms {
        Some(ra) => ra.max(60_000).max(prev * 2).min(30 * 60_000),
        None => (if prev <= 0 { base * 2 } else { prev * 2 }).min(MAX_BACKOFF_MS),
    }
}

/// Een voorbijgaande fout bij het kijken.
struct Transient { msg: String, retry_after_ms: Option<i64> }

// ───────────────────────── de watcher zelf ─────────────────────────
#[derive(Default, Clone)]
struct Extra {
    /// Er is voor deze "vrije periode" al gemeld (opnieuw gewapend als het blok weer volzet is).
    notified: bool,
    attempts: u32,
}
struct Watcher {
    cfg: WatchCfg,
    gen: u64,
    cancel: Arc<AtomicBool>,
    slots: Vec<WatchedSlot>,
    extra: HashMap<i64, Extra>,
    zones: Option<Vec<api::Zone>>,
    scans: Vec<i64>,
    no_zones: bool,
    me_id: Option<String>,
    backoff: i64,
    failing: bool,
    releases: Vec<i64>,
    /// Begin van elk blok op de gevolgde dagen (dag, start), uit de laatste openingsuren.
    day_starts: Vec<(String, i64)>,
}
impl Watcher {
    fn new(cfg: WatchCfg, gen: u64, cancel: Arc<AtomicBool>) -> Watcher {
        let slots = initial_slots(&cfg);
        Watcher { cfg, gen, cancel, slots, extra: HashMap::new(), zones: None, scans: Vec::new(), no_zones: false, me_id: None, backoff: 0, failing: false, releases: Vec::new(), day_starts: Vec::new() }
    }
    fn stopped(&self) -> bool { self.cancel.load(Ordering::SeqCst) || GEN.load(Ordering::SeqCst) != self.gen }
    /// Past de gedeelde toestand aan, maar alleen zolang dit nog de huidige watcher is.
    fn with(&self, f: impl FnOnce(&mut WatchState)) -> bool {
        let mut s = lock(&STATE);
        if GEN.load(Ordering::SeqCst) != self.gen || self.cancel.load(Ordering::SeqCst) { return false; }
        f(&mut s);
        true
    }
    fn publish(&self) { let sl = self.slots.clone(); self.with(|s| s.slots = sl); }
    fn event(&self, kind: &'static str, text: impl Into<String>) { let t = text.into(); self.with(|s| push_event(s, kind, t)); }
    /// Slaapt tot `until` (of tot de watcher stopt). false = gestopt.
    fn sleep_until(&self, until: i64) -> bool {
        loop {
            if self.stopped() { return false; }
            let left = until - now_ms();
            if left <= 0 { return true; }
            sleep_ms(left.min(250));
        }
    }
    fn active(st: &str) -> bool { matches!(st, "watching" | "free" | "booking") }
    fn name(&self, sl: &WatchedSlot) -> String {
        format!("{} {}", fmt_day_short(&sl.day), if sl.label.is_empty() { format!("blok {}", sl.id) } else { sl.label.clone() })
    }
    fn idx(&self, id: i64) -> Option<usize> { self.slots.iter().position(|s| s.id == id) }
    fn set_status(&mut self, id: i64, status: &'static str, detail: impl Into<String>) {
        if let Some(i) = self.idx(id) { self.slots[i].status = status; self.slots[i].detail = detail.into(); }
    }
    /// Stopt uit zichzelf: kijkvenster voorbij of niets meer te volgen. De laatste toestand blijft zichtbaar.
    fn finish(&self, why: &str) {
        let sl = self.slots.clone();
        let w = why.to_string();
        let done = self.with(|s| { s.slots = sl; s.running = false; s.phase = "done"; s.burst = false; s.next_check = None; s.next_release = None; push_event(s, "info", w); });
        if done {
            lock(&CANCEL).take();
            mark_inactive();
            log(format!("vrije plaatsen: klaar — {why}"));
        }
    }
    fn engine_busy() -> bool { matches!(crate::engine::snapshot().phase, "preparing" | "armed" | "firing") }

    fn run(&mut self) {
        // 1. Wachten op het kijkvenster.
        if self.cfg.from_ms > now_ms() && !self.sleep_until(self.cfg.from_ms) { return; }
        let had_task = lock(&STATE).task_at.is_some();
        if !self.with(|s| { s.phase = "watching"; s.task_at = None; }) { return; }
        if had_task {
            // De geplande start is nu niet meer nodig. Startte die taak deze app zelf, dan blijft ze nog even staan
            // (een lopende taak weghalen is niet nodig); de volgende start of stop ruimt ze op.
            if !started_by_task() {
                win::unschedule_watch();
                if let Some(mut sv) = load_saved() { if sv.active { sv.task_at = None; let _ = write_saved(&sv); } }
            }
            self.event("info", "Het kijkvenster is begonnen.");
        }
        let _awake = win::KeepAwake::start();

        // 2. Inchecktijden per zone (één keer) en wat je al hebt.
        match api::get_zones(self.cfg.loc) {
            Ok(z) => {
                let mut sc: Vec<i64> = z.iter().filter(|z| self.cfg.days.iter().any(|d| z.usable_on(&d.day))).filter_map(|z| z.scan_end_sec).collect();
                sc.sort();
                sc.dedup();
                self.scans = if sc.is_empty() { DEFAULT_SCAN_SEC.to_vec() } else { sc };
                self.zones = Some(z);
            }
            Err(_) => self.scans = DEFAULT_SCAN_SEC.to_vec(),
        }
        if self.stopped() { return; }
        self.me_id = me_id();
        self.refresh_mine();
        self.publish();

        // 3. Kijken.
        loop {
            if self.stopped() { return; }
            let now = now_ms();
            if now >= self.cfg.until_ms { self.finish("Het kijkvenster is voorbij."); return; }
            if !self.slots.iter().any(|s| Self::active(s.status)) { self.finish("Er is geen blok meer te volgen."); return; }
            if Self::engine_busy() {
                // De reservatie-motor gaat voor: niet kijken en zeker niet reserveren.
                let t = now + 5_000;
                self.with(|s| s.next_check = Some(t));
                if !self.sleep_until(t) { return; }
                continue;
            }
            match self.poll() {
                Ok(()) => {
                    if self.failing { log("vrije plaatsen: Blokmap antwoordt weer"); }
                    self.failing = false;
                    self.backoff = 0;
                    let n = now_ms();
                    self.with(|s| { s.error = None; s.last_check = Some(n); s.checks += 1; });
                    if let Err(t) = self.act() { self.transient(t); }
                }
                Err(t) => self.transient(t),
            }
            if self.stopped() { return; }
            self.publish();
            // 4. Volgende kijkbeurt.
            let now = now_ms();
            let (burst, next_rel) = burst_at(&self.releases, now);
            let mut wait = match (poll_override(), burst) {
                (Some(ms), _) => ms,
                (None, true) => BURST_MS + jitter(BURST_JITTER_MS),
                (None, false) => NORMAL_MS + jitter(NORMAL_JITTER_MS),
            };
            if self.backoff > 0 {
                wait = self.backoff;
            } else if !burst {
                // Niet over het begin van het volgende drukke moment heen slapen.
                if let Some(r) = next_rel { let start = r - BURST_BEFORE_MS; if start > now && start < now + wait { wait = (start - now).max(1000); } }
            }
            let next = (now + wait).min(self.cfg.until_ms.max(now + 200));
            self.with(|s| { s.burst = burst; s.next_release = next_rel; s.next_check = Some(next); });
            if !self.sleep_until(next) { return; }
        }
    }

    fn transient(&mut self, t: Transient) {
        let base = poll_override().unwrap_or(NORMAL_MS);
        self.backoff = next_backoff(self.backoff, base, t.retry_after_ms);
        if !self.failing { warn(format!("vrije plaatsen: {} — de app probeert het straks opnieuw", t.msg)); }
        self.failing = true;
        let m = t.msg;
        self.with(|s| s.error = Some(m));
    }

    /// Eén kijkbeurt: de bezetting van elke week met een gevolgde dag (één oproep per week, alleen lezen).
    fn poll(&mut self) -> Result<(), Transient> {
        let days: BTreeSet<String> = self.slots.iter().filter(|s| Self::active(s.status)).map(|s| s.day.clone()).collect();
        let weeks: BTreeSet<String> = days.iter().map(|d| monday_of(d)).collect();
        let mut by_id: HashMap<i64, SlotStats> = HashMap::new();
        let mut starts: Vec<(String, i64)> = Vec::new();
        for wk in weeks {
            if self.stopped() { return Ok(()); }
            let r = api::opening_times_stats(self.cfg.loc, &wk).map_err(|e| Transient { msg: format!("Geen verbinding met Blokmap ({})", e.msg()), retry_after_ms: None })?;
            let Some(list) = r.slots else {
                let ra = (r.status == 429).then(|| r.retry_after.filter(|x| x.is_finite() && *x > 0.0).map(|x| (x * 1000.0) as i64).unwrap_or(60_000));
                let msg = if r.status == 429 { "Blokmap vraagt om trager te kijken (te veel oproepen)".to_string() } else { format!("Blokmap antwoordt niet goed (HTTP {})", r.status) };
                return Err(Transient { msg, retry_after_ms: ra });
            };
            for o in list {
                if days.contains(&o.day) { if let Some(st) = o.starts_at { starts.push((o.day.clone(), st)); } }
                by_id.insert(o.id, o);
            }
        }
        for sl in self.slots.iter_mut() {
            let Some(o) = by_id.get(&sl.id) else { continue };
            if o.day != sl.day { continue; } // VEILIGHEID: een blok hoort altijd bij de gekozen dag
            sl.starts_at = o.starts_at.unwrap_or(sl.starts_at);
            sl.ends_at = o.ends_at.unwrap_or(sl.ends_at);
            sl.seats = o.seats;
            sl.free = o.free;
            if sl.label.is_empty() { sl.label = o.label(); }
        }
        let watched: Vec<(String, i64)> = self.slots.iter().filter(|s| Self::active(s.status) && s.starts_at > 0).map(|s| (s.day.clone(), s.starts_at)).collect();
        self.day_starts = starts;
        self.releases = release_moments(&watched, &self.day_starts, &self.scans);
        Ok(())
    }

    /// Wat er na een kijkbeurt te doen valt: voorbije blokken, opnieuw volzet, vrij → melden of reserveren.
    fn act(&mut self) -> Result<(), Transient> {
        let now = now_ms();
        for sl in self.slots.iter_mut() {
            if self.cfg.auto_book && Self::active(sl.status) && crate::guard::released(&sl.day, sl.id) {
                sl.status = "ended";
                sl.detail = "Incheckwacht: niet opnieuw boeken.".into();
            }
            if Self::active(sl.status) && sl.ends_at > 0 && sl.ends_at <= now { sl.status = "ended"; sl.detail.clear(); }
        }
        for sl in self.slots.iter_mut() {
            if sl.status == "free" && sl.free == Some(0) {
                sl.status = "watching";
                sl.detail.clear();
                if let Some(x) = self.extra.get_mut(&sl.id) { x.notified = false; } // opnieuw gewapend
            }
        }
        if self.slots.iter().any(|s| s.status == "booking") { self.follow_up(); }
        let cand: Vec<i64> = self.slots.iter()
            .filter(|s| s.status == "watching" && s.free.unwrap_or(0) > 0 && !self.extra.get(&s.id).map(|x| x.notified).unwrap_or(false))
            .map(|s| s.id).collect();
        if cand.is_empty() { return Ok(()); }
        // Vlak voor het melden of reserveren: is het niet al van jou?
        self.refresh_mine();
        let cand: Vec<i64> = cand.into_iter().filter(|id| self.idx(*id).map(|i| self.slots[i].status == "watching").unwrap_or(false)).collect();
        if cand.is_empty() { return Ok(()); }
        if !self.cfg.auto_book {
            let mut names = Vec::new();
            for id in &cand {
                let Some(i) = self.idx(*id) else { continue };
                let n = self.slots[i].free.unwrap_or(1);
                let name = self.name(&self.slots[i]);
                self.slots[i].status = "free";
                self.slots[i].detail.clear();
                self.extra.entry(*id).or_default().notified = true;
                log(format!("vrije plaatsen: {name} — {n} plaats(en) vrij"));
                self.event("free", format!("Plaats vrij: {name} ({n} vrij)."));
                names.push(name);
            }
            self.publish();
            if !names.is_empty() {
                let title = if names.len() == 1 { format!("Plaats vrij: {}", names[0]) } else { format!("{} blokken hebben een vrije plaats", names.len()) };
                win::notify(&title, &format!("{}{}. Reserveer snel op blokmap.com.", self.cfg.loc_name, if names.len() > 1 { format!(": {}", join_nl(&names)) } else { String::new() }));
            }
            return Ok(());
        }
        if Self::engine_busy() { return Ok(()); }
        // Meteen reserveren: één aanvraag per dag, alleen met blokken uit de keuze.
        let mut per_day: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for id in cand {
            let Some(i) = self.idx(id) else { continue };
            if self.extra.get(&id).map(|x| x.attempts).unwrap_or(0) >= MAX_ATTEMPTS { continue; }
            per_day.entry(self.slots[i].day.clone()).or_default().push(id);
        }
        let mut res = Ok(());
        for (day, ids) in per_day {
            if self.stopped() { break; }
            if let Err(t) = self.book(&day, &ids, true) { res = Err(t); break; }
        }
        self.publish();
        res
    }

    /// Kijkt welke gevolgde blokken je zelf al hebt (niet ingelogd of mislukt: niets veranderd).
    fn refresh_mine(&mut self) {
        let Some(id) = self.me_id.clone().or_else(me_id) else { return };
        self.me_id = Some(id.clone());
        let days: Vec<String> = self.cfg.days.iter().map(|d| d.day.clone()).collect();
        let Ok(list) = api::my_reservations_days(&id, &days) else { return };
        let ids: HashSet<i64> = self.slots.iter().map(|s| s.id).collect();
        let best = api::best_per_slot(&list, &ids);
        let mut changed = Vec::new();
        for sl in self.slots.iter_mut() {
            if !matches!(sl.status, "watching" | "free") { continue; }
            if best.get(&sl.id).map(|x| is_active(r_state(x))).unwrap_or(false) {
                sl.status = "mine";
                sl.detail.clear();
                changed.push(sl.id);
            }
        }
        for id in changed {
            let Some(c) = self.idx(id).map(|i| self.name(&self.slots[i])) else { continue };
            log(format!("vrije plaatsen: {c} — je hebt hier zelf al een reservatie"));
            self.event("info", format!("{c}: je hebt hier zelf al een reservatie, dus de app volgt dit blok niet meer."));
        }
    }

    /// Reserveert de vrije gevolgde blokken van één dag. `zones_ok` = de zonevoorkeur mag nog mee.
    fn book(&mut self, day: &str, ids: &[i64], zones_ok: bool) -> Result<(), Transient> {
        // VEILIGHEID: alleen in de stand "meteen reserveren", alleen blokken en een dag uit de keuze, één dag per aanvraag.
        let allowed: HashSet<i64> = self.cfg.days.iter().filter(|d| d.day == day).flat_map(|d| d.slot_ids.iter().copied()).collect();
        if !self.cfg.auto_book || ids.is_empty() || ids.iter().any(|id| !allowed.contains(id) || self.idx(*id).map(|i| self.slots[i].day != day).unwrap_or(true)) {
            error("vrije plaatsen: VEILIGHEID — aanvraag voor een blok buiten je keuze tegengehouden");
            return Ok(());
        }
        let Some(me) = self.me_id.clone().or_else(me_id) else {
            for id in ids { self.fail(*id, "Je bent niet (meer) ingelogd. Log opnieuw in."); }
            return Ok(());
        };
        if ids.iter().any(|&id| crate::guard::released(day, id)) {
            return Ok(());
        }
        self.me_id = Some(me.clone());
        let zones: Vec<i64> = if zones_ok && !self.no_zones { api::zone_prefs(&self.cfg.zone_ids, self.zones.as_deref(), day) } else { vec![] };
        let names: Vec<String> = ids.iter().filter_map(|id| self.idx(*id)).map(|i| self.name(&self.slots[i])).collect();
        for id in ids {
            self.set_status(*id, "booking", "");
            self.extra.entry(*id).or_default().attempts += 1;
        }
        self.publish();
        log(format!("vrije plaatsen: plaats vrij — reserveren: {}{}", join_nl(&names), if zones.is_empty() { String::new() } else { format!(" (voorkeur voor {} zone(s))", zones.len()) }));
        let r = match api::post(&format!("/locations/{}/reservations/{}", self.cfg.loc, me), api::probe_body(ids, &[], &zones), 30_000) {
            Ok(r) => r,
            Err(e) if e.is_expired() => {
                for id in ids { self.fail(*id, "Je sessie is verlopen. Log opnieuw in."); }
                return Ok(());
            }
            Err(e) => {
                // Kwam de aanvraag toch aan, dan ziet de app dat bij de volgende kijkbeurt (dan is het blok van jou).
                for id in ids { self.back_to_watching(*id); }
                self.refresh_mine();
                return Err(Transient { msg: format!("Reserveren: geen verbinding met Blokmap ({})", e.msg()), retry_after_ms: None });
            }
        };
        let c = r.code().to_string();
        log(format!("vrije plaatsen: aanvraag {day}: HTTP {}{}", r.status, if c.is_empty() { String::new() } else { format!(" {c}") }));
        if r.ok() {
            self.follow(ids, day);
            return Ok(());
        }
        if r.status == 429 || r.status >= 500 || r.status == 408 {
            for id in ids { self.back_to_watching(*id); }
            let ra = (r.status == 429).then(|| r.retry_after.filter(|x| x.is_finite() && *x > 0.0).map(|x| (x * 1000.0) as i64).unwrap_or(60_000));
            return Err(Transient { msg: format!("Reserveren: Blokmap is even niet bereikbaar (HTTP {})", r.status), retry_after_ms: ra });
        }
        let has = |n: &[&str]| { let l = c.to_ascii_lowercase(); n.iter().any(|x| l.contains(&x.to_ascii_lowercase())) };
        if has(&["Full"]) {
            if ids.len() > 1 {
                // Eén volzet blok mag de rest niet tegenhouden: elk apart.
                for id in ids { self.undo(*id); }
                for id in ids.to_vec() { self.book(day, &[id], zones_ok)?; }
                return Ok(());
            }
            let id = ids[0];
            let name = names.first().cloned().unwrap_or_default();
            self.after_lost(id, &name);
            return Ok(());
        }
        if has(&["Duplicate"]) && !has(&["Friend"]) {
            // Al van jou (bv. een eerdere aanvraag kwam toch aan)? Dan "mine"; anders botst het met een andere reservatie.
            for id in ids { if let Some(i) = self.idx(*id) { if self.slots[i].status == "booking" { self.slots[i].status = "watching"; } } }
            self.refresh_mine();
            for id in ids {
                if self.idx(*id).map(|i| self.slots[i].status == "watching").unwrap_or(false) {
                    self.fail(*id, "Je hebt op dat uur al een andere reservatie.");
                }
            }
            return Ok(());
        }
        if has(&["NotReservableYet"]) {
            for id in ids { self.back_to_watching(*id); }
            self.event("info", "Blokmap laat dit blok nog niet reserveren; de app blijft kijken.");
            return Ok(());
        }
        if has(&["TooLong"]) && ids.len() > 1 {
            for id in ids { self.undo(*id); }
            for id in ids.to_vec() { self.book(day, &[id], zones_ok)?; }
            return Ok(());
        }
        // Elk ander "nee" kan aan de zonevoorkeur liggen (zone weg, regels veranderd): één keer zonder.
        if !zones.is_empty() {
            warn(format!("vrije plaatsen: Blokmap aanvaardt de aanvraag met je zonevoorkeur niet ({}) — opnieuw zonder voorkeur", if c.is_empty() { format!("HTTP {}", r.status) } else { c.clone() }));
            self.no_zones = true;
            for id in ids { self.undo(*id); }
            return self.book(day, ids, false);
        }
        let why = refusal(&c, r.status);
        for id in ids { self.fail(*id, &why); }
        Ok(())
    }
    /// Deze aanvraag telt niet als poging (ze wordt meteen anders opnieuw verstuurd).
    fn undo(&mut self, id: i64) {
        if let Some(i) = self.idx(id) { if self.slots[i].status == "booking" { self.slots[i].status = "watching"; } }
        if let Some(x) = self.extra.get_mut(&id) { x.attempts = x.attempts.saturating_sub(1); }
    }
    fn back_to_watching(&mut self, id: i64) {
        if let Some(i) = self.idx(id) { if self.slots[i].status == "booking" { self.slots[i].status = "watching"; self.slots[i].detail.clear(); } }
        if self.extra.get(&id).map(|x| x.attempts).unwrap_or(0) >= MAX_ATTEMPTS {
            self.fail(id, "Na enkele pogingen nog altijd geen plaats gekregen.");
        }
    }
    /// Iemand anders was sneller (volzet of afgewezen): verder kijken, zonder meldingen.
    fn after_lost(&mut self, id: i64, name: &str) {
        self.back_to_watching(id);
        if self.idx(id).map(|i| self.slots[i].status == "watching").unwrap_or(false) {
            log(format!("vrije plaatsen: {name} — iemand anders was sneller, de app blijft kijken"));
            self.event("info", format!("{name}: iemand anders was net sneller. De app blijft kijken."));
        }
    }
    fn fail(&mut self, id: i64, why: &str) {
        let Some(i) = self.idx(id) else { return };
        if !Self::active(self.slots[i].status) { return; }
        let name = self.name(&self.slots[i]);
        self.slots[i].status = "failed";
        self.slots[i].detail = why.to_string();
        self.publish();
        error(format!("vrije plaatsen: {name} — reserveren lukte niet: {why}"));
        self.event("failed", format!("{name}: reserveren lukte niet. {why}"));
        win::notify(&format!("Plaats vrij: {name}"), &format!("Reserveren lukte niet ({}). Reserveer zelf op blokmap.com.", why.trim_end_matches('.')));
    }
    fn booked(&mut self, id: i64, x: &Value) {
        let Some(i) = self.idx(id) else { return };
        let zone = x.get("zone").and_then(|z| z.get("name")).and_then(|n| n.get("nl").and_then(|v| v.as_str()).or_else(|| n.as_str())).filter(|s| !s.is_empty()).map(|s| s.to_string());
        let seat = x.get("seatNumber").and_then(id_str);
        let detail = [zone, seat.map(|s| format!("plaats {s}"))].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        let name = self.name(&self.slots[i]);
        self.slots[i].status = "booked";
        self.slots[i].detail = detail.clone();
        self.publish();
        log(format!("vrije plaatsen: {name} gereserveerd{}", if detail.is_empty() { String::new() } else { format!(" ({detail})") }));
        self.event("booked", format!("Gereserveerd: {name}{}.", if detail.is_empty() { String::new() } else { format!(" ({detail})") }));
        win::notify(&format!("Gereserveerd: {name}"), &format!("{}{}.", self.cfg.loc_name, if detail.is_empty() { String::new() } else { format!(", {detail}") }));
    }
    /// Volgt een aanvaarde aanvraag tot ~90 s: Created → gereserveerd, Rejected → verder kijken.
    fn follow(&mut self, ids: &[i64], day: &str) {
        let until = now_ms() + FOLLOW_MS;
        loop {
            if !self.sleep_until(now_ms() + 3_000) { return; }
            self.check(ids, &[day.to_string()]);
            if !ids.iter().any(|id| self.idx(*id).map(|i| self.slots[i].status == "booking").unwrap_or(false)) { return; }
            if now_ms() >= until {
                self.event("info", "Blokmap verwerkt je aanvraag nog; de app kijkt het verder na.");
                return;
            }
        }
    }
    /// Blokken die nog op een uitslag wachten (na de eerste 90 s): bij elke kijkbeurt nakijken.
    fn follow_up(&mut self) {
        let ids: Vec<i64> = self.slots.iter().filter(|s| s.status == "booking").map(|s| s.id).collect();
        let days: Vec<String> = self.slots.iter().filter(|s| s.status == "booking").map(|s| s.day.clone()).collect::<BTreeSet<_>>().into_iter().collect();
        self.check(&ids, &days);
    }
    fn check(&mut self, ids: &[i64], days: &[String]) {
        let Some(me) = self.me_id.clone() else { return };
        let Ok(list) = api::my_reservations_days(&me, days) else { return };
        let set: HashSet<i64> = ids.iter().copied().collect();
        let best = api::best_per_slot(&list, &set);
        for id in ids {
            let Some(x) = best.get(id) else { continue }; // nog niet zichtbaar
            let st = r_state(x);
            if self.idx(*id).map(|i| self.slots[i].status != "booking").unwrap_or(true) { continue; }
            if matches!(st, "Created" | "Present") {
                let x = x.clone();
                self.booked(*id, &x);
            } else if !is_waiting(st) && !st.is_empty() {
                let name = self.idx(*id).map(|i| self.name(&self.slots[i])).unwrap_or_default();
                self.after_lost(*id, &name);
            }
        }
        self.publish();
    }
}

/// Een weigering van Blokmap in gewone taal.
fn refusal(code: &str, status: u16) -> String {
    let c = code.to_ascii_lowercase();
    let m = |n: &str| c.contains(&n.to_ascii_lowercase());
    if m("NotReservableAnymore") { "Dit blok kan je niet meer reserveren.".into() }
    else if m("Overlap") { "Dit blok overlapt met een andere reservatie van jou.".into() }
    else if m("TooLong") { "Zo lang na elkaar reserveren laat Blokmap niet toe.".into() }
    else if m("TooShort") { "Dit blok is te kort volgens Blokmap.".into() }
    else if m("Blacklist") { "Blokmap laat je tijdelijk niet reserveren (gemiste check-ins?).".into() }
    else if m("Acl") || m("Forbidden") || status == 403 { "Je mag in deze bibliotheek niet reserveren.".into() }
    else if m("Disabled") { "Reserveren staat uit in deze bibliotheek.".into() }
    else if m("OutOfBounds") { "Dit blok valt buiten wat je mag reserveren.".into() }
    else if code.is_empty() { format!("Blokmap weigert de aanvraag (HTTP {status}).") }
    else { format!("Blokmap weigert de aanvraag ({code}).") }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn releases_only_up_to_last_watched_block() {
        let d = "2026-12-10".to_string();
        let all = vec![(d.clone(), 1_000_000), (d.clone(), 2_000_000), (d.clone(), 3_000_000), ("2026-12-11".to_string(), 5_000_000)];
        let watched = vec![(d.clone(), 2_000_000)];
        let r = release_moments(&watched, &all, &[1200, 1800]);
        assert_eq!(r, vec![1_000_000 + 1_200_000, 1_000_000 + 1_800_000, 2_000_000 + 1_200_000, 2_000_000 + 1_800_000]);
    }
    #[test]
    fn burst_window() {
        let r = vec![1_000_000];
        assert_eq!(burst_at(&r, 1_000_000 - 61_000), (false, Some(1_000_000)));
        assert_eq!(burst_at(&r, 1_000_000 - 59_000), (true, Some(1_000_000)));
        assert_eq!(burst_at(&r, 1_000_000 + 5 * 60_000), (true, None));
        assert_eq!(burst_at(&r, 1_000_000 + 7 * 60_000), (false, None));
    }
    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(next_backoff(0, 60_000, None), 120_000);
        assert_eq!(next_backoff(120_000, 60_000, None), 240_000);
        assert_eq!(next_backoff(480_000, 60_000, None), 600_000);
        assert_eq!(next_backoff(0, 60_000, Some(5_000)), 60_000);
        assert_eq!(next_backoff(60_000, 60_000, Some(5_000)), 120_000);
        assert_eq!(next_backoff(0, 60_000, Some(300_000)), 300_000);
    }
    #[test]
    fn normalize_cleans_up() {
        let today = today_bxl();
        let tomorrow = add_days(&today, 1);
        let cfg = WatchCfg {
            loc: 70, from_ms: 0, until_ms: now_ms() + 3_600_000,
            days: vec![
                CfgDay { day: tomorrow.clone(), slot_ids: vec![5, 5, 6], slot_labels: vec!["a".into(), "a".into(), "b".into()] },
                CfgDay { day: today.clone(), slot_ids: vec![1], slot_labels: vec![] },
                CfgDay { day: tomorrow.clone(), slot_ids: vec![], slot_labels: vec![] },
            ],
            ..Default::default()
        };
        let n = normalize(cfg).unwrap();
        assert_eq!(n.days.len(), 2);
        assert_eq!(n.days[0].day, today);
        assert_eq!(n.days[1].slot_ids, vec![5, 6]);
        assert_eq!(n.days[1].slot_labels, vec!["a".to_string(), "b".to_string()]);
        let past = WatchCfg { loc: 70, until_ms: now_ms() + 1000, days: vec![CfgDay { day: add_days(&today, -1), slot_ids: vec![1], slot_labels: vec![] }], ..Default::default() };
        assert!(normalize(past).is_err());
        let none = WatchCfg { loc: 70, until_ms: now_ms() + 1000, ..Default::default() };
        assert_eq!(normalize(none).unwrap_err(), "Kies minstens één blok.");
    }
}
