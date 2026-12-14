//! Blokmap Reserveren — desktop-app (Rust, eigen venster).
#![windows_subsystem = "windows"]

mod api;
mod backend;
mod engine;
mod guard;
mod ipc;
mod login;
mod ui;
mod update;
mod util;
mod watch;
mod win;

use backend::{AUTO, NO_WINDOW};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;
use util::*;

/// Toont het venster van de draaiende app (gevraagd door een tweede start van de exe).
pub fn show_window() {
    win::show_main_window();
    ui::wake();
}
fn remove_instance_file() {
    if let Some(i) = read_json(&Files::instance()) {
        if i.get("pid").and_then(|p| p.as_u64()) == Some(std::process::id() as u64) { let _ = std::fs::remove_file(Files::instance()); }
    }
}
pub fn quit() -> ! {
    win::notify_shutdown();
    remove_instance_file();
    std::process::exit(0);
}
/// De gebruiker sluit de app zelf: kijken naar vrije plaatsen stopt mee, zodat het bij een volgende start niet
/// ongevraagd verder gaat. Een geplande latere start (Windows-taak) blijft staan. Een herstart na een update
/// gebruikt `quit()`: dan gaat het kijken gewoon verder.
pub fn quit_by_user() -> ! {
    if watch::needs_window() { watch::stop(); }
    quit();
}
/// De motor is gestopt: is er geen venster (meer) te zien, dan stopt de app.
fn on_engine_done() {
    std::thread::spawn(|| {
        sleep_ms(1500);
        if NO_WINDOW.load(Ordering::SeqCst) || engine::running() || login::active() || ui::visible() { return; }
        log("venster gesloten — app stopt");
        quit();
    });
}
/// Zelftest: bewijst dat de Windows-taak de exe echt start. Werkt alleen met een vers aanvraagbestand
/// (hooguit 5 minuten geldig), dus een vergeten bestand kan een echte start nooit tegenhouden.
fn self_test(args: &[String], auto: bool) {
    let req = data_dir().join("zelftest.json");
    let Some(until) = read_json(&req).and_then(|v| v.get("until").and_then(|u| u.as_f64())) else { return };
    let now = now_ms() as f64;
    if !(until > now && until < now + 5.0 * 60_000.0) { return; }
    let _ = std::fs::remove_file(&req);
    let out = json!({ "at": now_ms(), "version": VERSION, "argv": &args[1..], "execPath": win::self_exe().to_string_lossy(), "sea": true, "auto": auto, "data": data_dir().to_string_lossy(), "session": env("SESSIONNAME") });
    let _ = std::fs::write(data_dir().join("zelftest-uitslag.json"), out.to_string());
    std::process::exit(0);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    let auto = has("--auto");
    // Gestart door de Windows-taak van "Vrije plaatsen": het kijkvenster begint.
    let watch_start = has("--watch");
    AUTO.store(auto, Ordering::SeqCst);
    backend::WATCH_START.store(watch_start, Ordering::SeqCst);
    NO_WINDOW.store(has("--no-window") || env("BLOKMAP_NO_WINDOW").is_some(), Ordering::SeqCst);
    self_test(&args, auto);

    if let Some(i) = args.iter().position(|a| a == "--keep-awake") {
        let until = args.get(i + 1).and_then(|s| s.parse::<i64>().ok()).unwrap_or_else(|| now_ms() + 3_600_000);
        win::run_awake_helper(until);
    }

    let mut acquired = ipc::acquire();
    if acquired.is_none() && has("--after-update") {
        // De oude versie sluit nog af: even wachten tot ze het slot loslaat.
        for _ in 0..40 {
            sleep_ms(250);
            acquired = ipc::acquire();
            if acquired.is_some() { break; }
        }
    }
    let Some(server) = acquired else {
        // Er draait al een app: geef de opdracht door (geduldig, ze kan even bezig zijn) en stop zelf.
        let mut alive = false;
        for _ in 0..15 {
            if ipc::call("GET", "/api/ping", Duration::from_millis(2500)).is_some() { alive = true; break; }
            sleep_ms(1000);
        }
        if alive {
            if auto {
                match ipc::call("POST", "/api/auto", Duration::from_secs(30)) {
                    Some((_, r)) => log(format!("automatische start doorgegeven aan de open app{}", if r.get("started").and_then(|s| s.as_bool()) == Some(true) { "" } else { " (die was al bezig of klaar)" })),
                    None => error("automatische start doorgeven aan de open app is mislukt"),
                }
            }
            if watch_start {
                // De open app neemt het over; haar venster hoeft daarvoor niet naar voren te komen.
                if ipc::call("POST", "/api/watch/resume", Duration::from_secs(30)).is_none() { error("start van het kijkvenster doorgeven aan de open app is mislukt"); }
                if !auto { return; }
            }
            ipc::call("POST", "/api/show", Duration::from_secs(30));
        } else {
            error("er draait al een Blokmap Reserveren die niet antwoordt — deze start doet niets");
            if !auto && !watch_start && !NO_WINDOW.load(Ordering::SeqCst) {
                win::message_box("Er draait al een (oudere) Blokmap Reserveren op deze pc.\n\nSluit dat venster eerst en open de app dan opnieuw.", true);
            }
        }
        return;
    };
    server.serve(backend::dispatch);
    // De vorige exe na een update opruimen (de oude app is net gestopt; Windows laat het bestand soms pas even later los).
    std::thread::spawn(|| for _ in 0..20 { if update::cleanup() { break; } sleep_ms(500); });
    let _ = write_atomic(&Files::instance(), &json!({ "pipe": ipc::pipe_name(), "pid": std::process::id() }).to_string());
    log(format!("app gestart{} — v{VERSION}", if auto { " (automatisch)" } else if watch_start { " (kijkvenster vrije plaatsen)" } else if has("--after-update") { " (na update)" } else { "" }));
    if has("--after-update") { update::JUST_UPDATED.store(true, Ordering::SeqCst); }
    engine::set_on_done(on_engine_done);

    // Vrije plaatsen: een kijkvenster dat nog loopt (of nu begint) gaat verder, in de achtergrond.
    let watching = std::thread::spawn(watch::resume);
    if auto {
        // eerst de motor, het venster is bijzaak
        if !backend::auto_start() && !watch::running() && !watching.join().unwrap_or(false) {
            sleep_ms(2000);
            quit();
        }
    } else if watch_start && !watching.join().unwrap_or(false) {
        // De taak startte de app, maar er valt niets (meer) te volgen.
        log("kijkvenster vrije plaatsen: niets te volgen — app stopt");
        sleep_ms(1000);
        quit();
    }
    if NO_WINDOW.load(Ordering::SeqCst) {
        loop { std::thread::park(); }
    }
    if !auto {
        std::thread::spawn(|| { sleep_ms(1500); backend::ensure_awake_helper(); });
    }
    ui::run();
    // Venster weg (gesloten of niet kunnen openen): een lopende reservatie werkt eerst af.
    while engine::running() || login::active() { sleep_ms(500); }
    quit_by_user();
}
