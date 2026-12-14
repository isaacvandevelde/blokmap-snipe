//! Optional single-slot release for the Boekentoren. No batch cancellations.
use crate::{api, engine, watch, util::*};
use serde_json::Value;
use std::{collections::HashSet, sync::{Mutex, Once}, path::PathBuf};

const LOCATION: i64 = 70;
const LEAD: i64 = 120_000;
static CHECKED: Mutex<Option<(String, String)>> = Mutex::new(None);
static START: Once = Once::new();
static STATUS: Mutex<String> = Mutex::new(String::new());

fn file() -> PathBuf { data_dir().join("incheckwacht.json") }

fn setting() -> Option<String> {
    read_json(&file())?.get("owner")?.as_str().map(str::to_owned)
}

pub fn control(ui: &mut egui::Ui, owner: &str) {
    START.call_once(|| { std::thread::spawn(worker); });
    let mut enabled = setting().as_deref() == Some(owner);
    let status = lock(&STATUS).clone();
    let response = ui.checkbox(&mut enabled, "Incheckwacht").on_hover_text(format!(
        "Experimenteel · Boekentoren\nAnnuleer alleen het lopende gekozen tijdslot 2 minuten voor de inchecklimiet. Na één check-in stopt dit voor vandaag. Laat de app open. Geen garantie tegen strikes.\n{status}"
    ));
    if response.changed() {
        let value = serde_json::json!({"owner": if enabled { owner } else { "" }});
        if write_atomic(&file(), &value.to_string()).is_err() {
            report("Instelling niet bewaard.");
        } else {
            report(if enabled { "Ingeschakeld." } else { "Uitgeschakeld." });
        }
    }
}

fn report(msg: &str) {
    let mut last = lock(&STATUS);
    if last.as_str() != msg {
        log(format!("Incheckwacht: {msg}"));
        *last = msg.to_owned();
    }
}

fn key(owner: &str, day: &str, suffix: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(owner.as_bytes());
    data_dir().join(format!("guard-{hash:x}-{day}-{suffix}"))
}

pub fn released(day: &str, id: i64) -> bool {
    api::me().is_some_and(|m| key(&m.id, day, &id.to_string()).exists())
}

fn selected(day: &str) -> HashSet<i64> {
    let mut ids = HashSet::new();
    let mut include = |days: Vec<engine::CfgDay>| {
        for d in days.into_iter().filter(|d| d.day == day) { ids.extend(d.slot_ids); }
    };
    if let Some(c) = engine::load_config().filter(|c| c.loc == LOCATION) { include(c.days()); }
    if let Some(c) = watch::load_cfg().filter(|c| c.auto_book && c.loc == LOCATION) { include(c.days); }
    ids
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn present(rows: &[Value], day: &str) -> bool {
    rows.iter().any(|r| api::r_day(r) == day && api::r_state(r) == "Present")
}

fn candidate(rows: &[Value], day: &str, slot: i64) -> Option<String> {
    if present(rows, day) { return None; }
    let mut matching = rows.iter().filter(|r| api::r_day(r) == day && api::r_slot(r) == Some(slot));
    let r = matching.next()?;
    if matching.next().is_some() || api::r_state(r) != "Created" { return None; }
    let id = match &r["id"] {
        Value::String(s) => s.clone(),
        v => v.as_u64()?.to_string(),
    };
    valid_id(&id).then_some(id)
}

fn due(now: i64, start: i64, end: i64, grace: i64) -> bool {
    if grace <= LEAD || grace > end.saturating_sub(start) { return false; }
    let deadline = start.saturating_add(grace);
    now >= start && now >= deadline - LEAD && now < deadline
}

fn read(owner: &str, day: &str) -> Option<(Vec<Value>, i64)> {
    if setting().as_deref() != Some(owner) || today_bxl() != day || !valid_id(owner) { return None; }
    let response = api::get(&format!("/profiles/{owner}/reservations?inWeekOf={day}")).ok()?;
    if !response.ok() { return None; }
    let now = response.date?;
    if now.abs_diff(now_ms()) > 5_000 { return None; }
    let rows = response.data.as_array()?;
    if present(rows, day) {
        if write_atomic(&key(owner, day, "present"), "1").is_err() {
            *lock(&CHECKED) = Some((owner.to_owned(), day.to_owned()));
        }
        report("Ingecheckt. Vandaag wordt er niets meer geannuleerd.");
        return None;
    }
    Some((rows.clone(), now))
}

fn grace(rows: &[Value], slot: i64, zones: &[api::Zone]) -> Option<i64> {
    let r = rows.iter().find(|r| api::r_slot(r) == Some(slot) && api::r_state(r) == "Created")?;
    let zone = if let Some(id) = r["zoneId"].as_i64().or_else(|| r["zone"]["id"].as_i64()) {
        zones.iter().find(|z| z.id == id)?
    } else {
        let name = r["zone"]["name"]["nl"].as_str()?;
        let mut matches = zones.iter().filter(|z| z.name == name);
        let z = matches.next()?;
        if matches.next().is_some() { return None; }
        z
    };
    zone.scan_end_sec?.checked_mul(1000)
}

fn check(owner: &str, day: &str, slot: &api::SlotStats, start: i64, end: i64, zones: &[api::Zone]) -> Option<()> {
    let me = api::me()?;
    if me.id != owner { return None; }
    let (rows, now) = read(owner, day)?;
    let id = candidate(&rows, day, slot.id)?;
    let window = grace(&rows, slot.id, zones)?;
    if !due(now, start, end, window) { return Some(()); }

    // Re-read after the zone lookup. Never send a group ID or an opening time ID.
    if api::get_me().ok()?.id != owner { return None; }
    let (fresh, server_now) = read(owner, day)?;
    if candidate(&fresh, day, slot.id)? != id || grace(&fresh, slot.id, zones)? != window
        || !due(server_now, start, end, window) || !due(now_ms(), start, end, window)
        || !selected(day).contains(&slot.id) || key(owner, day, "present").exists()
        || setting().as_deref() != Some(owner) || api::me()?.id != owner { return None; }

    let marker = key(owner, day, &slot.id.to_string());
    // Persist before sending. A timeout is ambiguous, never retry a destructive request.
    std::fs::OpenOptions::new().write(true).create_new(true).open(marker).ok()?;
    report("Annulering niet bevestigd. Controleer Blokmap.");
    let reply = api::http(api::Req {
        method: "DELETE", url: format!("{}/reservations/{id}", api_base()),
        cookie: Some(&api::load_cookie()), body: None, timeout_ms: 8000, follow: false, bare: false,
    }).ok()?;
    if !reply.ok() { return None; }
    sleep_ms(1500);
    let (after, _) = read(owner, day)?;
    if after.iter().any(|r| api::r_slot(r) == Some(slot.id) && api::is_active(api::r_state(r))) { return None; }
    report(&format!("{} {} vrijgegeven.", day, slot.label()));
    Some(())
}

fn worker() {
    let mut cache: Option<(String, Vec<api::SlotStats>, Vec<api::Zone>)> = None;
    loop {
        sleep_ms(10_000);
        let Some(owner) = setting().filter(|s| !s.is_empty()) else { continue };
        let day = today_bxl();
        if lock(&CHECKED).as_ref().is_some_and(|(o,d)| o == &owner && d == &day)
            || key(&owner, &day, "present").exists() || engine::running() { continue; }
        let ids = selected(&day);
        if ids.is_empty() { continue; }
        if cache.as_ref().map(|c| &c.0) != Some(&day) {
            let Some(slots) = api::opening_times_stats(LOCATION, &day).ok().and_then(|s| s.slots) else {
                report("Geen openingsuren. Controleer je reservatie.");
                sleep_ms(30_000);
                continue;
            };
            let Ok(zones) = api::get_zones(LOCATION) else { sleep_ms(30_000); continue };
            cache = Some((day.clone(), slots, zones));
        }
        let Some((_, slots, zones)) = &cache else { continue };
        let now = now_ms();
        let mut current = slots.iter().filter(|s| s.day == day && ids.contains(&s.id)
            && s.starts_at.is_some_and(|a| a <= now) && s.ends_at.is_some_and(|b| now < b));
        let Some(s) = current.next() else { continue };
        if current.next().is_some() || key(&owner, &day, &s.id.to_string()).exists() { continue; }
        if let (Some(a), Some(b)) = (s.starts_at, s.ends_at) {
            let _ = check(&owner, &day, s, a, b, zones);
            sleep_ms(20_000);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_last_two_minutes_of_check_in() {
        for length in [90, 120] {
            let end = length * 60_000;
            assert!(!due(1_679_999, 0, end, 1_800_000));
            assert!(due(1_680_000, 0, end, 1_800_000));
            assert!(due(1_799_999, 0, end, 1_800_000));
            assert!(!due(1_800_000, 0, end, 1_800_000));
            assert!(due(1_080_000, 0, end, 1_200_000));
            assert!(!due(0, 0, end, 0));
        }
    }

    #[test]
    fn release_one_and_stop_after_any_check_in_today() {
        let day = "2026-12-15";
        let mut rows = vec![
            json!({"day":day,"openingTimeId":5,"id":"one","state":"Created"}),
            json!({"day":day,"openingTimeId":6,"id":"two","state":"Created"})
        ];
        assert_eq!(candidate(&rows, day, 5).as_deref(), Some("one"));
        rows[1]["state"] = json!("Present");
        assert!(candidate(&rows, day, 5).is_none());
        assert!(candidate(&rows, day, 6).is_none());
        rows[1]["day"] = json!("2026-12-14");
        assert_eq!(candidate(&rows, day, 5).as_deref(), Some("one"));
        rows.push(rows[0].clone());
        assert!(candidate(&rows, day, 5).is_none());
    }

    #[test]
    fn uncertain_states_and_invalid_ids_are_ignored() {
        for state in ["Pending","Queued","Rejected","Absent","Unknown","Present"] {
            let row = json!({"day":"d","openingTimeId":5,"id":"one","state":state});
            assert!(candidate(&[row], "d", 5).is_none());
        }
        for bad in ["", "..", "a/b", "one?all", "a,b"] { assert!(!valid_id(bad)); }
    }
}
