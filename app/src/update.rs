//! Nieuwe versies: kijken of er een is, en ze met één klik installeren.
//!
//! Kijken = één gewone GET naar de publieke releases van dit project op GitHub; er gaat niets over jou mee.
//! Installeren = de exe van die release downloaden, het SHA-256-controlegetal uit `SHA256SUMS.txt` van dezelfde
//! release nakijken, de nieuwe exe op dezelfde plaats zetten (de oude wordt `.old`) en opnieuw starten.
//! Omdat het pad hetzelfde blijft, blijft een geplande Windows-taak gewoon werken.
use crate::api::{self, Req};
use crate::util::*;
use crate::win;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

const REPO: &str = "isaacvandevelde/blokmap-snipe";
/// De releasepagina die de app opent. Altijd deze vaste link, nooit een link uit het antwoord.
pub const RELEASES_URL: &str = "https://github.com/isaacvandevelde/blokmap-snipe/releases/latest";
const ASSET: &str = "Blokmap.Reserveren.exe";
const SUMS: &str = "SHA256SUMS.txt";

/// Alleen voor de tests: een nagebootste GitHub (BLOKMAP_UPDATE_API = de repo-API, BLOKMAP_UPDATE_DL = de downloads).
pub fn test_server() -> bool { env("BLOKMAP_UPDATE_API").is_some() }
fn api_base() -> String { env("BLOKMAP_UPDATE_API").unwrap_or_else(|| format!("https://api.github.com/repos/{REPO}")) }
fn dl_base() -> String { env("BLOKMAP_UPDATE_DL").unwrap_or_else(|| format!("https://github.com/{REPO}/releases/download")) }

/// Deze start komt van een update (`--after-update`).
pub static JUST_UPDATED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug)]
pub struct Update {
    /// De tag zoals op GitHub ("v2.5").
    pub tag: String,
    /// Voor mensen ("2.5").
    pub version: String,
}

/// Staat het zoeken naar een nieuwe versie aan? (Uit = er staat een bestandje `geen-updatecheck` in de datamap.)
pub fn enabled() -> bool { !data_dir().join("geen-updatecheck").exists() }
pub fn set_enabled(on: bool) {
    let f = data_dir().join("geen-updatecheck");
    let _ = if on { std::fs::remove_file(f) } else { std::fs::write(f, "") };
}

/// "v2.10" / "2.4.0" → [2, 10, 0]
fn parse(v: &str) -> Option<[u64; 3]> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let mut out = [0u64; 3];
    let mut n = 0;
    for part in v.split('.') {
        if n == 3 { return None; }
        out[n] = part.parse().ok()?;
        n += 1;
    }
    (n > 0).then_some(out)
}

/// Is `tag` nieuwer dan deze versie?
fn is_newer(tag: &str, current: &str) -> bool {
    matches!((parse(tag), parse(current)), (Some(t), Some(c)) if t > c)
}

/// "2.4.0" → "2.4", "2.4.1" → "2.4.1": zoals de releases heten.
pub fn short(v: &str) -> String {
    let v = v.trim().trim_start_matches(['v', 'V']);
    v.strip_suffix(".0").unwrap_or(v).to_string()
}

/// De nieuwste release als die nieuwer is dan deze, anders `None`.
/// Doet niets als het uit staat, tegen een test-server (BLOKMAP_API) of met BLOKMAP_NO_UPDATE_CHECK.
pub fn check() -> Option<Update> {
    if !enabled() || (env("BLOKMAP_API").is_some() && !test_server()) || env("BLOKMAP_NO_UPDATE_CHECK").is_some() { return None; }
    let url = format!("{}/releases/latest", api_base());
    let r = api::http(Req { method: "GET", url, cookie: None, body: None, timeout_ms: 8000, follow: true, bare: true }).ok()?;
    if !r.ok() { return None; }
    let tag = r.data.get("tag_name")?.as_str()?.to_string();
    if r.data.get("draft").and_then(|d| d.as_bool()) == Some(true) || r.data.get("prerelease").and_then(|d| d.as_bool()) == Some(true) { return None; }
    // De tag komt in een URL terecht: alleen "v" + cijfers en punten.
    if !tag.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'v' || c == 'V') || parse(&tag).is_none() { return None; }
    if !is_newer(&tag, VERSION) { return None; }
    log(format!("nieuwe versie beschikbaar: {tag} (deze: v{VERSION})"));
    Some(Update { version: short(&tag), tag })
}

fn old_path(exe: &std::path::Path) -> PathBuf { exe.with_extension("exe.old") }
fn new_path(exe: &std::path::Path) -> PathBuf { exe.with_extension("exe.new") }

/// Ruimt de vorige exe op na een update. `true` = er ligt niets (meer). Draait de oude nog
/// (bv. als wakker-houder), dan lukt het een volgende keer.
pub fn cleanup() -> bool {
    let exe = win::self_exe();
    let mut clean = true;
    for p in [old_path(&exe), new_path(&exe)] {
        if p.exists() && std::fs::remove_file(&p).is_err() { clean = false; }
    }
    clean
}

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

/// Zoekt het controlegetal van de exe in `SHA256SUMS.txt` ("<hex>  Blokmap.Reserveren.exe").
fn expected_hash(sums: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (h, name) = (it.next()?, it.next()?);
        (name.trim_start_matches('*') == ASSET && h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_ascii_lowercase())
    })
}

/// Downloadt en installeert de update en start de nieuwe exe. Bij `Ok` moet de app zelf stoppen.
pub fn install(u: &Update) -> Result<(), String> {
    let exe = win::self_exe();
    let base = format!("{}/{}", dl_base(), u.tag);
    log(format!("update naar {}: downloaden", u.tag));
    let sums = api::download(&format!("{base}/{SUMS}"), 64 * 1024).map_err(|e| format!("Het controlegetal kon niet binnenkomen: {}", e.msg()))?;
    let want = expected_hash(&String::from_utf8_lossy(&sums)).ok_or("Deze release heeft geen controlegetal voor de exe.")?;
    let bin = api::download(&format!("{base}/{ASSET}"), 200 * 1024 * 1024).map_err(|e| format!("De nieuwe versie kon niet binnenkomen: {}", e.msg()))?;
    let got = hex(&Sha256::digest(&bin));
    if got != want || bin.len() < 1024 * 1024 || !bin.starts_with(b"MZ") {
        warn(format!("update geweigerd: controlegetal klopt niet ({got} ≠ {want})"));
        return Err("De download klopt niet (controlegetal verschilt). Er is niets veranderd.".into());
    }
    let (old, new) = (old_path(&exe), new_path(&exe));
    std::fs::write(&new, &bin).map_err(|e| format!("Kan niet schrijven naast de exe ({e}). Download de nieuwe versie zelf."))?;
    let _ = std::fs::remove_file(&old);
    // Een draaiende exe mag je hernoemen (niet wissen): oud opzij, nieuw op zijn plaats.
    if let Err(e) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(format!("Kan de oude versie niet vervangen ({e}). Download de nieuwe versie zelf."));
    }
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("Kan de nieuwe versie niet plaatsen ({e}). Er is niets veranderd."));
    }
    log(format!("update naar {} geplaatst — herstarten", u.tag));
    std::process::Command::new(&exe).arg("--after-update").spawn().map_err(|e| format!("Bijgewerkt, maar de nieuwe versie startte niet ({e}). Open de app opnieuw."))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions() {
        assert!(is_newer("v2.4", "2.3.0"));
        assert!(is_newer("v2.10", "2.9.0"));
        assert!(is_newer("v2.4.1", "2.4.0"));
        assert!(!is_newer("v2.4", "2.4.0"));
        assert!(!is_newer("v2.3", "2.4.0"));
        assert!(!is_newer("nightly", "2.4.0"));
        assert_eq!(short("2.4.0"), "2.4");
        assert_eq!(short("v2.4.1"), "2.4.1");
    }
    #[test]
    fn sums() {
        let h = "a".repeat(64);
        assert_eq!(expected_hash(&format!("{h}  Blokmap.Reserveren.exe\n")), Some(h.clone()));
        assert_eq!(expected_hash(&format!("{h} *Blokmap.Reserveren.exe")), Some(h.clone()));
        assert_eq!(expected_hash(&format!("{h}  iets-anders.exe")), None);
        assert_eq!(expected_hash("kort  Blokmap.Reserveren.exe"), None);
    }
}
