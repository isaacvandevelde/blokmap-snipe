//! Sessie (cookies) en de oproepen naar de Blokmap-API.
use crate::util::*;
use base64::Engine as _;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

pub fn is_active(state: &str) -> bool { matches!(state, "Pending" | "Queued" | "Created" | "Present") }
pub fn is_waiting(state: &str) -> bool { matches!(state, "Pending" | "Queued") }

// ───────────────────────── http ─────────────────────────
pub struct Resp {
    pub status: u16,
    pub data: Value,
    pub text: String,
    /// Date-header (ms)
    pub date: Option<i64>,
    pub retry_after: Option<f64>,
    pub set_cookies: Vec<String>,
}
impl Resp {
    pub fn ok(&self) -> bool { (200..300).contains(&self.status) }
    pub fn code(&self) -> &str { self.data.get("blokmapCode").and_then(|v| v.as_str()).unwrap_or("") }
}

fn agent() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        let cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .tls_config(tls)
            .user_agent(UA)
            .timeout_global(Some(Duration::from_secs(15)))
            .build();
        ureq::Agent::new_with_config(cfg)
    })
}
fn net_err(e: ureq::Error) -> Fail {
    let m = match &e {
        ureq::Error::Timeout(_) => "geen antwoord binnen de tijd".to_string(),
        ureq::Error::HostNotFound => "blokmap.com niet gevonden (geen internet?)".to_string(),
        ureq::Error::Io(io) => format!("geen verbinding ({io})"),
        other => format!("verbinding mislukt ({other})"),
    };
    Fail::Other(m)
}

pub struct Req<'a> {
    pub method: &'a str,
    pub url: String,
    pub cookie: Option<&'a str>,
    pub body: Option<String>,
    pub timeout_ms: u64,
    pub follow: bool,
    /// Alleen User-Agent en Accept (voor de klokmeting).
    pub bare: bool,
}
pub fn http(r: Req) -> Res<Resp> {
    let timeout = Some(Duration::from_millis(r.timeout_ms));
    macro_rules! prep {
        ($b:expr) => {{
            let mut b = $b.config().timeout_global(timeout).max_redirects(if r.follow { 10 } else { 0 }).max_redirects_will_error(false).build();
            b = b.header("Accept", "application/json");
            if !r.bare {
                b = b.header("Content-Type", "application/json").header("Origin", "https://blokmap.com").header("Referer", "https://blokmap.com/");
            }
            if let Some(c) = r.cookie { if !c.is_empty() { b = b.header("Cookie", c); } }
            b
        }};
    }
    let res = match r.method {
        "DELETE" => prep!(agent().delete(&r.url)).call(),
        "POST" => {
            let b = prep!(agent().post(&r.url));
            match &r.body { Some(s) => b.send(s.as_str()), None => b.send_empty() }
        }
        _ => prep!(agent().get(&r.url)).call(),
    };
    let mut res = res.map_err(net_err)?;
    let status = res.status().as_u16();
    let h = res.headers();
    let hs = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let date = hs("date").and_then(|s| parse_http_date(&s));
    let retry_after = hs("retry-after").and_then(|s| s.trim().parse::<f64>().ok());
    let set_cookies: Vec<String> = h.get_all("set-cookie").iter().filter_map(|v| v.to_str().ok().map(|s| s.to_string())).collect();
    let text = res.body_mut().with_config().limit(16 * 1024 * 1024).read_to_string().map_err(net_err)?;
    let data = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(Resp { status, data, text, date, retry_after, set_cookies })
}

/// Haalt een bestand binnen (volgt doorverwijzingen), hoogstens `limit` bytes. Alleen voor de updater.
pub fn download(url: &str, limit: u64) -> Res<Vec<u8>> {
    let mut res = agent().get(url).config().timeout_global(Some(Duration::from_secs(180))).max_redirects(10).build().call().map_err(net_err)?;
    let status = res.status().as_u16();
    if !(200..300).contains(&status) { return Err(Fail::Other(format!("download mislukt (HTTP {status})"))); }
    res.body_mut().with_config().limit(limit).read_to_vec().map_err(net_err)
}

// ───────────────────────── cookies ─────────────────────────
// Het inlogbewijs staat versleuteld op schijf met Windows DPAPI (CryptProtectData, alleen voor deze
// Windows-gebruiker). Geen eigen sleutels of wachtwoorden: Windows beheert de sleutel. Het bestand is
// `CK_MARK` + base64 van het DPAPI-blok, zodat een versleuteld en een (oud) leesbaar bestand nooit verward worden.
// Een leesbaar bestand (van v2.4 of ouder) wordt bij het eerste lezen meteen versleuteld bewaard.
const CK_MARK: &str = "blokmap-dpapi-v1:";
static CK_LOCK: Mutex<()> = Mutex::new(());
static CK_BAD_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// DPAPI voor de huidige Windows-gebruiker, zonder ooit een venster te tonen. None = mislukt.
fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};
    let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        if protect {
            let descr = crate::win::wide("Blokmap Reserveren");
            CryptProtectData(&input, descr.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        }
    };
    if ok == 0 || out.pbData.is_null() { return None; }
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
    unsafe { LocalFree(out.pbData as _); }
    Some(v)
}
/// "naam=waarde; …" → de inhoud van het bestand (versleuteld). None = DPAPI werkte niet.
fn seal_cookie(c: &str) -> Option<String> {
    let blob = dpapi(c.trim().as_bytes(), true)?;
    Some(format!("{CK_MARK}{}\n", base64::engine::general_purpose::STANDARD.encode(blob)))
}
/// De inhoud van het bestand → "naam=waarde; …". `Err(())` = versleuteld maar niet te ontsleutelen.
fn open_cookie(file: &str) -> Result<String, ()> {
    let b64 = file.trim().strip_prefix(CK_MARK).ok_or(())?;
    let blob = base64::engine::general_purpose::STANDARD.decode(b64.trim()).map_err(|_| ())?;
    let plain = dpapi(&blob, false).ok_or(())?;
    String::from_utf8(plain).map(|s| s.trim().to_string()).map_err(|_| ())
}
/// Overschrijft de inhoud van een bestand ter plaatse met nullen (voor het oude, leesbare inlogbewijs).
fn wipe_in_place(p: &std::path::Path) {
    use std::io::Write;
    let Ok(len) = std::fs::metadata(p).map(|m| m.len()) else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(p) {
        let _ = f.write_all(&vec![0u8; len as usize]);
        let _ = f.sync_all();
    }
}
fn write_cookie_file(c: &str, wipe_old: bool) {
    let p = Files::cookies();
    let Some(content) = seal_cookie(c) else {
        // Zonder DPAPI geen inlogbewijs op schijf: liever opnieuw inloggen dan het leesbaar bewaren.
        error("inlogbewijs kon niet versleuteld worden (Windows-beveiliging) — het wordt niet bewaard");
        return;
    };
    if !wipe_old { let _ = write_atomic(&p, &content); return; }
    // Eerst het versleutelde bestand volledig klaarzetten, dan pas het leesbare wissen en vervangen.
    let mut t = p.as_os_str().to_owned();
    t.push(".tmp");
    let t = std::path::PathBuf::from(t);
    if std::fs::write(&t, &content).is_err() { let _ = write_atomic(&p, &content); return; }
    if let Ok(f) = std::fs::File::open(&t) { let _ = f.sync_all(); }
    wipe_in_place(&p);
    for _ in 0..20 {
        if std::fs::rename(&t, &p).is_ok() { return; }
        sleep_ms(15);
    }
    let _ = std::fs::write(&p, &content);
    let _ = std::fs::remove_file(&t);
}
pub fn load_cookie() -> String {
    let _g = lock(&CK_LOCK);
    let Ok(mut raw) = std::fs::read_to_string(Files::cookies()) else { return String::new() };
    let blank = |s: &str| s.trim_matches(|c: char| c.is_whitespace() || c == '\0').is_empty();
    if blank(&raw) {
        // Leeg of alleen nullen: het versleutelen werd onderbroken net voor het vervangen. Het versleutelde
        // bestand staat dan nog klaar onder zijn tijdelijke naam.
        let mut t = Files::cookies().into_os_string();
        t.push(".tmp");
        match std::fs::read_to_string(&t) {
            Ok(s) if s.starts_with(CK_MARK) => { let _ = std::fs::rename(&t, Files::cookies()); raw = s; }
            _ => return String::new(),
        }
    }
    let raw = raw.trim();
    if raw.starts_with(CK_MARK) {
        return match open_cookie(raw) {
            Ok(c) => { CK_BAD_LOGGED.store(false, std::sync::atomic::Ordering::SeqCst); c }
            Err(()) => {
                // Kapot bestand of een andere Windows-gebruiker: gewoon uitgelogd (het loginscherm verschijnt).
                if !CK_BAD_LOGGED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    warn("je opgeslagen login kon niet gelezen worden (ander Windows-account of beschadigd bestand) — log opnieuw in");
                }
                String::new()
            }
        };
    }
    // Nog leesbaar (van een oudere versie of een test): meteen versleuteld bewaren en het leesbare overschrijven.
    let c = raw.to_string();
    write_cookie_file(&c, true);
    log("opgeslagen login versleuteld (Windows DPAPI)");
    c
}
pub fn save_cookie(c: &str) {
    let _g = lock(&CK_LOCK);
    write_cookie_file(c, false);
}
pub fn delete_cookie() {
    let _g = lock(&CK_LOCK);
    let _ = std::fs::remove_file(Files::cookies());
    let mut t = Files::cookies().into_os_string();
    t.push(".tmp");
    let _ = std::fs::remove_file(t);
}
/// "a=1; b=2" → lijst in dezelfde volgorde.
pub fn cookie_jar(s: &str) -> Vec<(String, String)> {
    let mut jar: Vec<(String, String)> = Vec::new();
    for p in s.split(';') {
        if let Some(i) = p.find('=') {
            if i > 0 {
                let (k, v) = (p[..i].trim().to_string(), p[i + 1..].trim().to_string());
                jar_set(&mut jar, k, v);
            }
        }
    }
    jar
}
pub fn jar_set(jar: &mut Vec<(String, String)>, k: String, v: String) {
    if k.is_empty() { return; }
    match jar.iter_mut().find(|(n, _)| *n == k) {
        Some(e) => e.1 = v,
        None => jar.push((k, v)),
    }
}
pub fn jar_get<'a>(jar: &'a [(String, String)], k: &str) -> Option<&'a str> {
    jar.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
}
pub fn jar_str(jar: &[(String, String)]) -> String {
    jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}
/// Alleen wat de app nodig heeft.
pub fn keep_session_cookies(jar: &[(String, String)]) -> String {
    let mut keep = Vec::new();
    for n in ["blokmap_access_token", "blokmap_refresh_token", "connect.sid"] {
        if let Some(v) = jar_get(jar, n) { keep.push((n.to_string(), v.to_string())); }
    }
    jar_str(&keep)
}
fn merge_set_cookies(cookie: &str, res: &Resp) -> Option<String> {
    if !res.ok() || !res.set_cookies.iter().any(|s| s.starts_with("blokmap_access_token=")) { return None; }
    let mut jar = cookie_jar(cookie);
    for s in &res.set_cookies {
        let f = s.split(';').next().unwrap_or("");
        if let Some(i) = f.find('=') { if i > 0 { jar_set(&mut jar, f[..i].trim().to_string(), f[i + 1..].to_string()); } }
    }
    Some(jar_str(&jar))
}
fn me_status(cookie: &str, timeout_ms: u64) -> Res<u16> {
    Ok(http(Req { method: "GET", url: format!("{}/auth/me", api_base()), cookie: Some(cookie), body: None, timeout_ms, follow: true, bare: false })?.status)
}
fn post_refresh(cookie: &str, timeout_ms: u64) -> Res<Resp> {
    http(Req { method: "POST", url: format!("{}/token/refresh", auth_base()), cookie: Some(cookie), body: None, timeout_ms, follow: false, bare: false })
}
/// Controleert cookies die (nog) niet opgeslagen zijn; ververst ze als het toegangsbewijs al verlopen is.
pub fn validate_cookie(cookie: &str) -> Res<Option<String>> {
    if jar_get(&cookie_jar(cookie), "blokmap_access_token").is_some() && me_status(cookie, 10_000)? == 200 {
        return Ok(Some(cookie.to_string()));
    }
    let res = post_refresh(cookie, 15_000)?;
    match merge_set_cookies(cookie, &res) {
        Some(m) if me_status(&m, 10_000)? == 200 => Ok(Some(m)),
        _ => Ok(None),
    }
}
/// Vervaltijd (ms) uit een Blokmap-token (JWT); None als het niet te lezen is.
pub fn jwt_exp(t: &str) -> Option<i64> {
    let part = t.split('.').nth(1)?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    v.get("exp")?.as_f64().filter(|e| e.is_finite()).map(|e| (e * 1000.0) as i64)
}
pub fn token_exp(name: &str) -> Option<i64> {
    jwt_exp(jar_get(&cookie_jar(&load_cookie()), name)?)
}

// De refresh-token is eenmalig bruikbaar: nooit twee verversingen tegelijk. Wie wacht, krijgt de uitslag van de lopende.
struct Refresh { running: bool, seq: u64, last: Res<()> }
static REFRESH: Mutex<Refresh> = Mutex::new(Refresh { running: false, seq: 0, last: Ok(()) });
static REFRESH_CV: Condvar = Condvar::new();
pub fn refresh_session() -> Res<()> {
    {
        let mut st = lock(&REFRESH);
        if st.running {
            let seq = st.seq;
            while st.seq == seq { st = REFRESH_CV.wait(st).unwrap_or_else(|p| p.into_inner()); }
            return st.last.clone();
        }
        st.running = true;
    }
    let res = (|| -> Res<()> {
        let cookie = load_cookie();
        if jar_get(&cookie_jar(&cookie), "blokmap_refresh_token").is_none() {
            return Err(Fail::SessionExpired("Je bent niet ingelogd.".into()));
        }
        // Ruime wachttijd: afbreken terwijl Blokmap het token al omwisselde, zou de login kosten.
        let r = post_refresh(&cookie, 45_000)?;
        match merge_set_cookies(&cookie, &r) {
            Some(m) => { save_cookie(&m); log("sessie ververst"); Ok(()) }
            // Serverfout of te druk: de login zelf is dan niet ongeldig, dus gewoon later opnieuw proberen.
            None if r.status >= 500 || r.status == 429 || r.status == 408 => other(format!("Blokmap-login antwoordt niet goed (HTTP {})", r.status)),
            None => Err(Fail::expired()),
        }
    })();
    let mut st = lock(&REFRESH);
    st.running = false;
    st.seq += 1;
    st.last = res.clone();
    REFRESH_CV.notify_all();
    res
}
fn wait_refresh_idle() {
    let mut st = lock(&REFRESH);
    while st.running { st = REFRESH_CV.wait(st).unwrap_or_else(|p| p.into_inner()); }
}
/// Ververst alleen als het toegangsbewijs niet lang genoeg meer geldig is (elke verversing wisselt het token om).
pub fn ensure_fresh_session(valid_until: i64) -> Res<bool> {
    if let Some(exp) = token_exp("blokmap_access_token") { if exp > valid_until { return Ok(false); } }
    refresh_session()?;
    Ok(true)
}

#[derive(Default)]
pub struct Opts { pub post: bool, pub body: Option<Value>, pub no_auth: bool, pub timeout_ms: Option<u64> }
/// Eén oproep naar de Blokmap-API, met automatisch verversen van de sessie bij 401.
pub fn bm(path: &str, o: Opts) -> Res<Resp> {
    let auth = !o.no_auth;
    let body = o.body.as_ref().map(|b| b.to_string());
    let go = |cookie: &str| http(Req {
        method: if o.post { "POST" } else { "GET" },
        url: format!("{}{}", api_base(), path),
        cookie: if auth { Some(cookie) } else { None },
        body: body.clone(),
        timeout_ms: o.timeout_ms.unwrap_or(15_000),
        follow: true,
        bare: false,
    });
    if auth { wait_refresh_idle(); }
    let mut used = load_cookie();
    let mut r = go(&used)?;
    if r.status == 401 && auth {
        if load_cookie() == used { refresh_session()?; } // anders heeft iemand anders net ververst
        used = load_cookie();
        r = go(&used)?;
        if r.status == 401 { return Err(Fail::expired()); }
    }
    Ok(r)
}
pub fn get(path: &str) -> Res<Resp> { bm(path, Opts::default()) }
pub fn get_public(path: &str) -> Res<Resp> { bm(path, Opts { no_auth: true, ..Default::default() }) }
pub fn post(path: &str, body: Value, timeout_ms: u64) -> Res<Resp> {
    bm(path, Opts { post: true, body: Some(body), timeout_ms: Some(timeout_ms), ..Default::default() })
}

// ───────────────────────── gegevens ─────────────────────────
#[derive(Clone, Serialize, Debug)]
pub struct Me { pub id: String, pub username: String, pub name: String }
static ME: Mutex<Option<Me>> = Mutex::new(None);
pub fn me() -> Option<Me> { lock(&ME).clone() }
pub fn clear_me() { *lock(&ME) = None; }
fn s(v: &Value, k: &str) -> String { v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string() }
fn full_name(v: &Value) -> String {
    [s(v, "firstName"), s(v, "lastName")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ")
}
pub fn get_me() -> Res<Me> {
    let r = get("/auth/me")?;
    if r.status == 401 || r.status == 403 { return Err(Fail::expired()); }
    let id = r.data.get("id").and_then(id_str);
    let (true, Some(id)) = (r.status == 200, id) else {
        return other(format!("profiel ophalen mislukt (HTTP {})", r.status)); // serverfout is geen verlopen sessie
    };
    let username = s(&r.data, "username");
    let name = Some(full_name(&r.data)).filter(|n| !n.is_empty()).unwrap_or_else(|| username.clone());
    let m = Me { id, username, name };
    *lock(&ME) = Some(m.clone());
    Ok(m)
}

/// Een openingsblok zoals Blokmap het geeft.
#[derive(Clone, Debug)]
pub struct Slot { pub id: i64, pub day: String, pub start_time: String, pub end_time: String, pub starts_at: String, pub reservable_from: Option<String> }
impl Slot {
    fn from(v: &Value) -> Option<Slot> {
        Some(Slot {
            id: v.get("id")?.as_i64()?,
            day: s(v, "day"),
            start_time: s(v, "startTime"),
            end_time: s(v, "endTime"),
            starts_at: s(v, "startsAt"),
            reservable_from: v.get("reservableFrom").and_then(|x| x.as_str()).map(|x| x.to_string()),
        })
    }
    pub fn start(&self) -> String { self.start_time.chars().take(5).collect() }
    pub fn end(&self) -> String { self.end_time.chars().take(5).collect() }
    pub fn label(&self) -> String { format!("{}–{}", self.start(), self.end()) }
    pub fn rf_ms(&self) -> Option<i64> { self.reservable_from.as_deref().and_then(parse_iso) }
}
fn opening_times(loc: i64, week_of: &str) -> Res<Option<Vec<Slot>>> {
    let r = get_public(&format!("/locations/{loc}/opening-times?inWeekOf={week_of}"))?;
    match r.data.as_array() {
        Some(a) => Ok(Some(a.iter().filter_map(Slot::from).collect())),
        None => other(format!("openingsuren ophalen mislukt (HTTP {})", r.status)),
    }
}
pub fn get_slots(loc: i64, day: &str) -> Res<Vec<Slot>> {
    let mut v: Vec<Slot> = opening_times(loc, day)?.unwrap_or_default().into_iter().filter(|o| o.day == day).collect();
    v.sort_by(|a, b| a.starts_at.cmp(&b.starts_at));
    Ok(v)
}

/// Een openingsblok met de bezetting van nu (voor "Vrije plaatsen"). Los van `Slot`, dat de motor zelf opbouwt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SlotStats {
    pub id: i64,
    pub day: String,
    pub start_time: String,
    pub end_time: String,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    pub reservable_from: Option<i64>,
    /// Reserveerbare (gedeelde) plaatsen en hoeveel er nu vrij zijn; None = Blokmap gaf geen cijfers.
    pub seats: Option<i64>,
    pub free: Option<i64>,
}
impl SlotStats {
    pub fn start(&self) -> String { self.start_time.chars().take(5).collect() }
    pub fn end(&self) -> String { self.end_time.chars().take(5).collect() }
    pub fn label(&self) -> String { format!("{}–{}", self.start(), self.end()) }
    fn from(v: &Value) -> Option<SlotStats> {
        let id = v.get("id")?.as_i64()?;
        let (day, start_time, end_time) = (s(v, "day"), s(v, "startTime"), s(v, "endTime"));
        let starts_at = v.get("startsAt").and_then(parse_iso_v).or_else(|| bxl_ms(&day, &start_time));
        let ends_at = v.get("endsAt").and_then(parse_iso_v).or_else(|| {
            // Zonder einde: de duur uit de uren, opgeteld bij de start (zo blijft het consistent met startsAt).
            let (a, b) = (bxl_ms(&day, &start_time)?, bxl_ms(&day, &end_time)?);
            Some(starts_at? + (b - a).max(0))
        });
        let st = v.get("stats").filter(|x| x.is_object());
        let seats = st.and_then(|x| x.get("sharedSeatCount")).and_then(|x| x.as_i64());
        let occ = st.and_then(|x| x.get("sharedOccupancy")).and_then(|x| x.as_i64());
        let free = match (seats, occ) { (Some(a), Some(b)) => Some((a - b).max(0)), _ => None };
        Some(SlotStats { id, day, start_time, end_time, starts_at, ends_at, reservable_from: v.get("reservableFrom").and_then(parse_iso_v), seats, free })
    }
}
/// "2026-12-10" + "09:00:00" (klok in Brussel) → ms.
fn bxl_ms(day: &str, time: &str) -> Option<i64> {
    let t: String = time.chars().take(8).collect();
    let t = if t.len() == 5 { format!("{t}:00") } else { t };
    let n = chrono::NaiveDateTime::parse_from_str(&format!("{day} {t}"), "%Y-%m-%d %H:%M:%S").ok()?;
    let naive = n.and_utc().timestamp_millis();
    Some(naive - bxl_offset_ms(naive - 3_600_000))
}
/// Antwoord op de openingsuren met bezetting. `slots` = None bij een fout (zie `status` en `retry_after`).
pub struct StatsResp { pub status: u16, pub retry_after: Option<f64>, pub slots: Option<Vec<SlotStats>> }
/// De openingsuren van een hele week met hun bezetting (openbaar, alleen lezen; geen login nodig).
pub fn opening_times_stats(loc: i64, week_of: &str) -> Res<StatsResp> {
    let r = get_public(&format!("/locations/{loc}/opening-times?inWeekOf={week_of}&openingTimeStatsIncludes[]=stats"))?;
    let slots = if r.ok() { r.data.as_array().map(|a| a.iter().filter_map(SlotStats::from).collect()) } else { None };
    Ok(StatsResp { status: r.status, retry_after: r.retry_after, slots })
}

#[derive(Clone, Serialize, Debug)]
pub struct DaySlot { pub id: i64, pub start: String, pub end: String, #[serde(rename = "reservableFrom")] pub reservable_from: String }
impl DaySlot { pub fn label(&self) -> String { format!("{}–{}", self.start, self.end) } }
#[derive(Clone, Serialize, Debug)]
pub struct UpcomingDay { pub day: String, #[serde(rename = "reservableFrom")] pub reservable_from: String, pub slots: Vec<DaySlot> }
impl UpcomingDay { pub fn rf_ms(&self) -> i64 { parse_iso(&self.reservable_from).unwrap_or(0) } }
/// VEILIGHEID: enkel dagen na vandaag waarvan de reservatie nog NIET open is.
pub fn get_upcoming_days(loc: i64) -> Res<Vec<UpcomingDay>> {
    let t = today_bxl();
    let mut by_id: HashMap<i64, Slot> = HashMap::new();
    let mut last_err = None;
    let mut any = false;
    for wk in [t.clone(), add_days(&t, 7), add_days(&t, 14)] {
        match opening_times(loc, &wk) {
            Ok(Some(list)) => { any = true; for o in list { by_id.insert(o.id, o); } }
            Ok(None) => {}
            Err(e) => last_err = Some(e),
        }
    }
    if !any { if let Some(e) = last_err { return Err(e); } }
    let mut by_day: BTreeMap<String, Vec<Slot>> = BTreeMap::new();
    for o in by_id.into_values() { by_day.entry(o.day.clone()).or_default().push(o); }
    let now = now_ms();
    let mut out = Vec::new();
    for (day, mut slots) in by_day {
        slots.sort_by(|a, b| a.starts_at.cmp(&b.starts_at));
        if !(day > t && !slots.is_empty() && slots.iter().all(|x| x.rf_ms().map(|r| r > now).unwrap_or(false))) { continue; }
        out.push(UpcomingDay {
            reservable_from: slots[0].reservable_from.clone().unwrap_or_default(),
            slots: slots.iter().map(|x| DaySlot { id: x.id, start: x.start(), end: x.end(), reservable_from: x.reservable_from.clone().unwrap_or_default() }).collect(),
            day,
        });
    }
    Ok(out)
}

#[derive(Clone, Serialize, Debug)]
pub struct Location { pub id: i64, pub name: String, pub city: String, #[serde(skip)] pub waiting_room_sec: Option<f64> }
fn loc_from(v: &Value) -> Option<Location> {
    Some(Location {
        id: v.get("id")?.as_i64()?,
        name: s(v, "name"),
        city: s(v, "city"),
        waiting_room_sec: v.get("waitingRoomPeriod").and_then(|w| w.as_array()).and_then(|a| a.first()).and_then(|x| x.as_f64()).filter(|x| x.is_finite()),
    })
}
pub fn get_locations() -> Vec<Location> {
    let mut out: Vec<Location> = Vec::new();
    if let Ok(r) = get_public("/locations/70") { if let Some(l) = loc_from(&r.data) { out.push(l); } }
    if let Ok(r) = get_public("/locations/search?language=nl&page=1&perPage=64&isReservable=true") {
        if let Some(a) = r.data.get("data").and_then(|d| d.as_array()) {
            for v in a { if let Some(l) = loc_from(v) { if !out.iter().any(|x| x.id == l.id) { out.push(l); } } }
        }
    }
    out
}
pub fn get_location(loc: i64) -> Res<Location> {
    let r = get_public(&format!("/locations/{loc}"))?;
    loc_from(&r.data).ok_or_else(|| Fail::Other("Locatie niet gevonden.".into()))
}

/// Een zone (bv. een tafel) binnen een locatie. Je kan er bij het reserveren een voorkeur voor opgeven.
#[derive(Clone, Serialize, Debug)]
pub struct Zone {
    pub id: i64,
    pub name: String,
    pub seats: i64,
    #[serde(skip)] pub active_from: String,
    #[serde(skip)] pub active_until: String,
    #[serde(skip)] pub reservable_from: String,
    #[serde(skip)] pub reservable_until: String,
    /// Inchecken voor een blok kan tot zoveel seconden na de start (`reservationScanPeriodEnd`); daarna vervallen gemiste reservaties.
    #[serde(skip)] pub scan_end_sec: Option<i64>,
}
/// Zoveel zones neemt Blokmap hoogstens aan als voorkeur.
pub const MAX_ZONE_PREFS: usize = 6;
impl Zone {
    fn from(v: &Value) -> Option<Zone> {
        let id = v.get("id")?.as_i64()?;
        let n = v.get("name");
        let name = ["nl", "en", "fr", "de"].iter().find_map(|l| n?.get(l)?.as_str().map(|x| x.trim()).filter(|x| !x.is_empty()))
            .or_else(|| n?.as_str().map(|x| x.trim()).filter(|x| !x.is_empty()))
            .map(|x| x.to_string()).unwrap_or_else(|| format!("Zone {id}"));
        Some(Zone { id, name, seats: v.get("seatCount").and_then(|x| x.as_i64()).unwrap_or(0), active_from: s(v, "activeFrom"), active_until: s(v, "activeUntil"), reservable_from: s(v, "reservableFrom"), reservable_until: s(v, "reservableUntil"),
            scan_end_sec: v.get("reservationScanPeriodEnd").and_then(|x| x.as_array()).and_then(|a| a.first()).and_then(|x| x.as_i64()).filter(|x| *x > 0 && *x < 6 * 3600) })
    }
    /// Kan je op die dag in deze zone reserveren? (Zelfde regel als de site: actief en reserveerbaar op die dag.)
    pub fn usable_on(&self, day: &str) -> bool {
        let before = |limit: &str| limit.is_empty() || day < limit;
        self.active_from.as_str() <= day && before(&self.active_until) && !self.reservable_from.is_empty() && self.reservable_from.as_str() <= day && before(&self.reservable_until)
    }
}
/// Alle zones van een locatie, op naam gesorteerd.
pub fn get_zones(loc: i64) -> Res<Vec<Zone>> {
    let r = get_public(&format!("/locations/{loc}/zones"))?;
    let Some(a) = r.data.as_array() else { return other(format!("zones ophalen mislukt (HTTP {})", r.status)); };
    let mut z: Vec<Zone> = a.iter().filter_map(Zone::from).collect();
    z.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
    Ok(z)
}
/// Een verdieping op het grondplan van een locatie: een tekening (SVG) en per zone het vlak waar ze ligt.
/// De punten van een vlak staan in de eenheden van het plan (0..width, 0..height).
#[derive(Clone, Debug)]
pub struct GroundPlan { pub id: i64, pub name: String, pub width: f32, pub height: f32, pub areas: Vec<PlanArea> }
#[derive(Clone, Debug)]
pub struct PlanArea { pub zone_id: i64, pub points: Vec<[f32; 2]> }
/// De grondplannen van een locatie (openbaar). Plannen zonder afmetingen worden overgeslagen.
pub fn get_ground_plans(loc: i64) -> Res<Vec<GroundPlan>> {
    let r = get_public(&format!("/locations/{loc}/ground-plans"))?;
    let Some(a) = r.data.as_array() else { return other(format!("grondplan ophalen mislukt (HTTP {})", r.status)); };
    let num = |v: &Value| v.as_f64().map(|x| x as f32).filter(|x| x.is_finite());
    let plans = a.iter().filter_map(|g| {
        let areas = g.get("areas").and_then(|x| x.as_array()).map(|list| list.iter().filter_map(|ar| {
            let points: Vec<[f32; 2]> = ar.get("points")?.as_array()?.iter().filter_map(|pt| Some([num(pt.get(0)?)?, num(pt.get(1)?)?])).collect();
            (points.len() >= 3).then(|| PlanArea { zone_id: ar.get("zoneId").and_then(|x| x.as_i64()).unwrap_or(0), points })
        }).collect()).unwrap_or_default();
        Some(GroundPlan { id: g.get("id")?.as_i64()?, name: s(g, "name"), width: g.get("width").and_then(num)?, height: g.get("height").and_then(num)?, areas })
    }).filter(|g| g.width > 0.0 && g.height > 0.0).collect();
    Ok(plans)
}
/// De tekening van één grondplan (SVG). Sommige zijn enkele MB groot.
pub fn get_plan_svg(loc: i64, plan: i64) -> Res<String> {
    let r = bm(&format!("/locations/{loc}/ground-plans/{plan}/svg"), Opts { no_auth: true, timeout_ms: Some(40_000), ..Default::default() })?;
    if !r.ok() { return other(format!("grondplan ophalen mislukt (HTTP {})", r.status)); }
    Ok(r.text)
}
/// Zoveel vrienden (study buddies) laat Blokmap hoogstens meeboeken.
pub const MAX_FRIENDS: usize = 5;
/// De voorkeur zoals ze verstuurd mag worden: alleen zones die op die dag bestaan, zonder dubbels, hoogstens zes.
/// Zonder zonelijst (niet kunnen ophalen) blijft de opgeslagen voorkeur staan.
pub fn zone_prefs(wanted: &[i64], zones: Option<&[Zone]>, day: &str) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for id in wanted {
        if out.contains(id) { continue; }
        if zones.map(|all| all.iter().any(|z| z.id == *id && z.usable_on(day))).unwrap_or(true) { out.push(*id); }
        if out.len() == MAX_ZONE_PREFS { break; }
    }
    out
}

#[derive(Clone, Serialize, Debug)]
pub struct Friend { pub id: String, pub name: String }
pub fn get_friends() -> Res<Vec<Friend>> {
    let m = match me() { Some(m) => m, None => get_me()? };
    let r = get(&format!("/profiles/{}/friends", m.id))?;
    Ok(r.data.as_array().map(|a| {
        a.iter()
            .filter(|f| f.get("acceptedAt").map(|x| !x.is_null() && x.as_str() != Some("")).unwrap_or(false))
            .filter_map(|f| Some(Friend { id: f.get("id").and_then(id_str)?, name: full_name(f) }))
            .collect()
    }).unwrap_or_default())
}

// Reservaties blijven ruwe JSON: de app leest er maar een paar velden uit.
pub fn r_state(x: &Value) -> &str { x.get("state").and_then(|v| v.as_str()).unwrap_or("") }
pub fn r_day(x: &Value) -> &str { x.get("day").and_then(|v| v.as_str()).unwrap_or("") }
pub fn r_slot(x: &Value) -> Option<i64> { x.get("openingTimeId").and_then(|v| v.as_i64()) }
fn res_array(r: &Resp) -> Res<Vec<Value>> {
    r.data.as_array().cloned().ok_or_else(|| Fail::Other(format!("reservaties ophalen mislukt (HTTP {})", r.status)))
}
pub fn my_reservations(me_id: &str, day: &str) -> Res<Vec<Value>> {
    let list = res_array(&get(&format!("/profiles/{me_id}/reservations?inWeekOf={day}"))?)?;
    if list.iter().any(|x| r_day(x) == day) { return Ok(list); }
    // vangnet als de weekfilter anders werkt
    let all = get(&format!("/profiles/{me_id}/reservations"))?;
    Ok(match all.data.as_array() {
        Some(a) => a.iter().filter(|x| r_day(x) == day).cloned().collect(),
        None => list,
    })
}
/// Reservaties voor meerdere dagen: één oproep per week, met hetzelfde vangnet als hierboven.
pub fn my_reservations_days(me_id: &str, days: &[String]) -> Res<Vec<Value>> {
    if days.len() == 1 { return my_reservations(me_id, &days[0]); }
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut put = |x: &Value, out: &mut Vec<Value>| {
        match x.get("id").and_then(id_str) {
            Some(id) => { if seen.insert(id) { out.push(x.clone()); } }
            None => out.push(x.clone()),
        }
    };
    let mut missing: Vec<String> = Vec::new();
    let mut weeks: Vec<String> = Vec::new();
    for d in days { let m = monday_of(d); if !weeks.contains(&m) { weeks.push(m); } }
    for wk in weeks {
        let in_wk: Vec<&String> = days.iter().filter(|d| monday_of(d) == wk).collect();
        let list = res_array(&get(&format!("/profiles/{me_id}/reservations?inWeekOf={}", in_wk[0]))?)?;
        for x in &list { put(x, &mut out); }
        for d in in_wk { if !list.iter().any(|x| r_day(x) == d.as_str()) { missing.push(d.clone()); } }
    }
    if !missing.is_empty() {
        let all = get(&format!("/profiles/{me_id}/reservations"))?;
        if let Some(a) = all.data.as_array() { for x in a { if missing.iter().any(|d| d == r_day(x)) { put(x, &mut out); } } }
    }
    Ok(out)
}
fn rank(state: &str) -> i32 {
    match state { "Created" | "Present" => 5, "Queued" => 4, "Pending" => 3, "Rejected" | "Absent" => 1, _ => 0 }
}
/// Per blok de "beste" reservatie (een gelukte wint van een afgewezen).
pub fn best_per_slot(list: &[Value], ids: &HashSet<i64>) -> HashMap<i64, Value> {
    let mut m: HashMap<i64, Value> = HashMap::new();
    for x in list {
        let Some(id) = r_slot(x) else { continue };
        if !ids.contains(&id) { continue; }
        let better = m.get(&id).map(|cur| rank(r_state(x)) > rank(r_state(cur))).unwrap_or(true);
        if better { m.insert(id, x.clone()); }
    }
    m
}

// ───────────────────────── klokverschil ─────────────────────────
/// Klokverschil met Blokmap (server min pc, in ms). De Date-header is afgekapt op de seconde, dus elke
/// meting geeft een marge van 1 s; door metingen op verschillende momenten te combineren wordt die smal.
/// lo/hi = zekere onder- en bovengrens, offset = het midden, n = aantal gelukte metingen.
#[derive(Clone, Copy, Debug)]
pub struct Offset { pub offset: f64, pub lo: f64, pub hi: f64, pub n: usize, pub inconsistent: bool }
pub fn server_offset() -> Offset {
    let mut m = measure_offset();
    // Spreken de metingen elkaar tegen, dan is de klok van de pc net verzet (Windows zet ze af en toe gelijk): opnieuw meten.
    if m.inconsistent {
        sleep_ms(700);
        let again = measure_offset();
        if again.n > 0 { m = again; }
    }
    m
}
pub fn warm_connection(loc: i64, timeout_ms: u64) {
    let _ = http(Req { method: "GET", url: format!("{}/locations/{loc}", api_base()), cookie: None, body: None, timeout_ms, follow: true, bare: true });
}
fn measure_offset() -> Offset {
    let (mut lo, mut hi) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut mids: Vec<f64> = Vec::new();
    for _ in 0..9 {
        let t0 = now_ms();
        let r = http(Req { method: "GET", url: format!("{}/locations/70", api_base()), cookie: None, body: None, timeout_ms: 8000, follow: true, bare: true });
        let t1 = now_ms();
        if let Ok(Resp { date: Some(st), .. }) = r {
            if t1 - t0 < 3000 {
                lo = lo.max((st - t1) as f64);
                hi = hi.min((st + 1000 - t0) as f64);
                mids.push(st as f64 + 500.0 - (t0 + t1) as f64 / 2.0);
            }
        }
        sleep_ms(130);
    }
    if mids.is_empty() { return Offset { offset: 0.0, lo: -400.0, hi: 400.0, n: 0, inconsistent: false }; }
    if lo > hi {
        // metingen spreken elkaar tegen (klok versprong tijdens het meten): val terug op de mediaan
        mids.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let m = mids[mids.len() / 2];
        return Offset { offset: m, lo: m - 500.0, hi: m + 500.0, n: mids.len(), inconsistent: true };
    }
    Offset { offset: (lo + hi) / 2.0, lo, hi, n: mids.len(), inconsistent: false }
}

/// Wat de gebruiker plakte (Cookie-Editor JSON of "naam=waarde; …") → "naam=waarde; …".
pub fn parse_cookie_input(txt: &str) -> String {
    let txt = txt.trim();
    if let Ok(v) = serde_json::from_str::<Value>(txt) {
        let list: Vec<Value> = match &v {
            Value::Array(a) => a.clone(),
            Value::Object(o) => match o.get("cookies").and_then(|c| c.as_array()) { Some(a) => a.clone(), None => vec![v.clone()] },
            _ => vec![],
        };
        let pairs: Vec<String> = list.iter().filter_map(|x| {
            let n = x.get("name")?.as_str().filter(|s| !s.is_empty())?;
            let val = x.get("value")?.as_str().filter(|s| !s.is_empty())?;
            Some(format!("{n}={val}"))
        }).collect();
        if !pairs.is_empty() { return pairs.join("; "); }
    }
    let t = if txt.len() >= 7 && txt[..7].eq_ignore_ascii_case("cookie:") { txt[7..].trim_start() } else { txt };
    t.split(|c| c == ';' || c == '\n' || c == '\t')
        .map(|p| p.trim())
        .filter(|p| match p.find('=') {
            Some(i) if i > 0 => p[..i].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '%' | '-')),
            _ => false,
        })
        .collect::<Vec<_>>()
        .join("; ")
}
/// De aanvraag zoals de site ze zelf verstuurt. `zone_ids` is de voorkeur voor zones, in volgorde (leeg = elke zone is goed).
pub fn probe_body(slot_ids: &[i64], friend_ids: &[String], zone_ids: &[i64]) -> Value {
    json!({ "reservations": slot_ids.iter().map(|id| json!({ "openingTimeId": id })).collect::<Vec<_>>(), "friendIds": friend_ids, "zonePreferences": zone_ids })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cookie_sealed_with_dpapi() {
        let c = "blokmap_access_token=A1; blokmap_refresh_token=R1";
        let file = seal_cookie(c).expect("DPAPI");
        assert!(file.starts_with(CK_MARK));
        assert!(!file.contains("blokmap_") && !file.contains("R1;"));
        assert_eq!(open_cookie(&file), Ok(c.to_string()));
        assert_eq!(open_cookie(&format!("{CK_MARK}bm90IGRwYXBp\n")), Err(()));
        assert_eq!(open_cookie(&format!("{CK_MARK}@@@")), Err(()));
        assert_eq!(open_cookie(c), Err(()));
    }
    #[test]
    fn stats_from_opening_time() {
        let v = json!({ "id": 7, "day": "2026-12-10", "startTime": "09:00:00", "endTime": "12:30:00", "startsAt": "2026-12-10T08:00:00Z", "reservableFrom": "2026-12-03T08:00:00Z",
            "stats": { "sharedSeatCount": 10, "sharedOccupancy": 12, "exclusiveSeatCount": 0, "exclusiveOccupancy": 0, "nonReservableSeatCount": 3 } });
        let s = SlotStats::from(&v).unwrap();
        assert_eq!((s.seats, s.free), (Some(10), Some(0)));
        assert_eq!(s.label(), "09:00–12:30");
        assert_eq!(s.ends_at.unwrap() - s.starts_at.unwrap(), 210 * 60_000);
        let no = SlotStats::from(&json!({ "id": 8, "day": "2026-07-01", "startTime": "09:00:00", "endTime": "10:00:00" })).unwrap();
        assert_eq!((no.seats, no.free), (None, None));
        // zomertijd: 09:00 in Brussel = 07:00 UTC
        assert_eq!(no.starts_at, parse_iso("2026-07-01T07:00:00Z"));
    }
}
