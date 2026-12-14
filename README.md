## Incheckwacht (experimental Windows fork)

Build from source as described below, then select **Incheckwacht** in the top bar. The upstream v2.5 executable does not have this option. Leave the app running with the PC awake, online and signed in. Hover over the checkbox for status.

- Scope is your saved Boekentoren plan and last **Meteen reserveren** selection (location 70). This includes matching reservations made manually. The option is off by default and stays enabled for the account until unchecked.
- For an 08:00 start with check-in until 08:30, the earliest cancellation attempt is 08:28. Only the current opening time is eligible, including when it lasts two hours. A 20-minute window instead gives 08:18. The app reads the zone settings and never guesses a missing deadline.
- One **Present** record anywhere on your account stops all releases for that Brussels date, even after a restart. A gap may still require you to check in again. See [Blokmap check-ins](https://github.com/Blokmap/docs/blob/main/docs/user/students/checking-in.md) and [cancellations](https://github.com/Blokmap/docs/blob/main/docs/user/students/managing-reservations.md).
- Only an unambiguous **Created** record with the same individual reservation ID on two reads is eligible. A local marker prevents repeated attempts and automatic rebooking of the same slot. A failure or timeout also suppresses retries for that slot. Check the website manually if a release is unconfirmed.

**Live compatibility is unverified.** This implementation assumes a single-record `DELETE /api/reservations/{reservationId}` without a body. There is no batch fallback. Verify that contract before enabling. Network outages, a concurrent check-in, server policy or a sleeping PC can still result in a missed check-in or an unwanted cancellation. Release seats as soon as you know you won't attend.

Run `cargo test --locked guard::tests` from `app` on Windows. The tests use synthetic records only.

## Upstream documentation

<p align="center"><img src="docs/banner.svg" alt="blokmap-snipe: a stick figure sniper aiming at a study desk" width="100%"></p>

A small Windows app that books your [Blokmap](https://blokmap.com) study seat for you the moment booking opens, even while you're asleep. It can also watch blocks that are full and tell you when a seat frees up. The interface is in Dutch.

## Download

Get **`Blokmap.Reserveren.exe`** from the [latest release](../../releases/latest). It's one file of about 14 MB and there's nothing to install. Windows SmartScreen may warn you about a new app that few people have downloaded yet: click *More info → Run anyway*. Only do that with the exe from this page.

Each release also has a `SHA256SUMS.txt`. To check your download, run `Get-FileHash Blokmap.Reserveren.exe` in PowerShell and compare the hash. If your antivirus flags the exe, it's a false positive: the exe is built on GitHub straight from this source, and you can [report it](https://www.microsoft.com/en-us/wdsi/filesubmission) or open an issue.

**Updating.** From v2.4 on, the app tells you when a new version is out (*Bijwerken naar …* in the top bar). One click downloads it, checks it and restarts; your login and scheduled plan stay. See the [changelog](CHANGELOG.md) for what changed in each version. The older Node version (v1.2, 92 MB, opens in an Edge window) is still on the [releases page](../../releases).

## How it works

1. Open the app and click **Inloggen op Blokmap**. The real Blokmap site opens inside the app; log in with your normal account. The app notices when you're in and takes it from there. It never sees your password.
2. **Waar en wanneer**: pick a location, one or more days that open at the same time, and your time slots.
3. **Extra** (optional): add buddies and up to six preferred zones (tables) in order, from the list or the floor plan.
4. **Starten**: choose **Automatisch** and the app adds a Windows scheduled task that wakes the PC and starts it just before booking opens, plus a few backup starts. Or choose **In dit venster wachten** and leave the window open. **Test of alles klaar staat** checks that everything is ready.

At opening time the app sends one request per day and keeps track of the waiting room and the lottery. If a slot is rejected, it tries once more. Your zone preference travels with each request the way the site sends it; if Blokmap refuses it, the app asks again without one. Your login and settings stay on your own PC in `%LOCALAPPDATA%\BlokmapReserveren`; the login tokens in there are encrypted with Windows DPAPI, so only your own Windows account can read them. Besides blokmap.com, the app only contacts GitHub, to see whether a newer version exists (you can turn that off under *Hoe werkt het?*).

If Google or Microsoft refuse to sign you in inside the app, open **Lukt het niet?** on the login screen: you can log in through a separate Edge window or paste your cookies by hand.

## Free seats (Vrije plaatsen)

Is a block full? Seats come back during the day: reservations lapse when people don't check in on time, and others delete theirs. Open the **Vrije plaatsen** tab, pick the location, days and blocks you want, and set from when until when the app should look. It reads Blokmap's public seat counts about once a minute, and every 10 seconds around the moment unclaimed reservations lapse (the end of the check-in period after each block starts). When a seat is free you get a Windows notification; click it to bring the app to the front and book on blokmap.com.

Switch on **Meteen reserveren** and the app books the seat itself, with your zone preference, and tells you the result. Use that only for blocks you will attend. Without it the app only reads; it never sends a reservation to find out whether there is room. The app has to stay open while it watches (minimised is fine). If the window starts later, Windows starts the app at that time.

## Requirements

- Windows 10 or 11 with the WebView2 runtime. Windows 11 has it built in, and so does an up-to-date Windows 10.
- Microsoft Edge only for the fallback login.
- At opening time, and while the app watches for free seats, the PC must be on and online, so don't let it sleep or hibernate.

## Build from source

Requires Rust (stable, MSVC toolchain). The tests are Node scripts (Node 20 or newer) that drive the exe against a local mock of Blokmap.

```
cd app
cargo build --release             # writes target\release\blokmap-reserveren.exe
cargo build                       # debug build, used by the tests by default
node test/run-test.cjs simple     # booking engine against the mock
node test/ui-test.cjs             # the real window from login to result
node test/update-test.cjs         # the updater against a fake GitHub release
node test/watch-test.cjs          # the free-seat watcher: a full block frees up
```

Set `APP_EXE` to test another exe. The source is in `app/src`: `engine.rs` is the booking engine, `watch.rs` the free-seat watcher, `api.rs` the Blokmap client, `win.rs` the scheduled tasks, keep-awake and notifications, `update.rs` the version check and updater, and `ui/` the window (egui).

## Releasing

1. Bump `version` in `app/Cargo.toml` and add a `## [X.Y] - date` section to [CHANGELOG.md](CHANGELOG.md).
2. Commit, then publish a GitHub release tagged `vX.Y` **as a pre-release**, with the changelog section as its notes.
3. The [`Release bouwen`](.github/workflows/release.yml) workflow checks the version and changelog, runs the tests, builds the exe, signs it (once SignPath is set up), attaches the exe and `SHA256SUMS.txt`, and marks the release as latest. Only then do existing apps offer the update.

## Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org). See the [code signing policy](CODE_SIGNING_POLICY.md) for who can sign, what gets signed and what the app sends over the network. *(Signing starts once the SignPath application is approved; until then releases are unsigned.)*

## License

[MIT](LICENSE)

*Not affiliated with Blokmap. Only book seats you'll actually use: a no-show earns you a strike.*
