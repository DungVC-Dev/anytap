//! The commands. A helper per phone (`serve --socket`) stays up between them.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::flow::{ACTIONS, ANDROID_BUTTONS, IPHONE_ONLY};
use crate::guard;
use crate::phone::{Platform, Result};

const USAGE: &str = "usage: anytap <flow.json> [--device <name|id>[,…]|all] [--install <apk|ipa|app>] [--log] [--before] [--artifacts-root <dir>] [--session <name>] [--json]
       anytap do '<action json or array>' [--app <id>] [--device …] [--out <dir>] [--log] [--labels all|changed|none] [--prompt-labels \"Allow, …\"]
       anytap devices | check | serve [--install …] | status | stop | lock   [--device …]
iPhone steps beyond Android's: pinch, two_finger_tap, two_finger_drag, set_slider, set_picker, orientation,
       set_appearance, set_clipboard, assert_clipboard, set_location (`anytap stop` gives the iPhone its own location back)
       anytap amplitude plan|code|key|match …
       anytap auto start|do|stop    Android Auto: the phone on a car's screen
       anytap evidence <sheet.json> | --folder <project root>
       anytap update [on|off|status]
       anytap setup [--uninstall]   the skills for Claude Code, Codex, Antigravity, Gemini CLI and Cursor
With Xcode (their own --help tells more):
       anytap simulator …           flows on the iOS Simulator and iPhone Duo
       anytap carplay …             phone + CarPlay flows
       anytap runner …              an iPhone through XCUITest: recording, a permission reset, Siri; a flow with a step
                                    only it does (any step before iOS 26, touch on iOS 26) goes to it by itself
       anytap review|report|map|clean …
       anytap tools install [axe|baguette]";
const MIN_SDK: u64 = 29;
/// What a Simulator is counted as: anytap drives its own.
const MIN_IOS: u64 = crate::ios::NATIVE_IOS as u64;
const SETUP: [&str; 4] = ["launch", "launch_arguments", "optional_permission_labels", "keep_conditions"];

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn cache() -> PathBuf {
    std::env::var_os("ANYTAP_CACHE").map_or_else(|| home().join("Library/Caches/anytap"), PathBuf::from)
}

// MARK: - Arguments

#[derive(Default, Clone)]
struct Arguments {
    words: Vec<String>,
    options: std::collections::HashMap<String, String>,
    json: bool,
    log: bool,
    before: bool,
}

fn arguments(args: &[String]) -> Result<Arguments> {
    let mut parsed = Arguments::default();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        let (name, inline) = a.split_once('=').map_or((a.as_str(), None), |(n, v)| (n, Some(v.to_owned())));
        match name {
            "--json" => parsed.json = true,
            "--log" => parsed.log = true,
            "--before" => parsed.before = true,
            "--device" | "--install" | "--artifacts-root" | "--session" | "--app" | "--out" | "--labels" | "--prompt-labels" => {
                let value = inline.or_else(|| args.next().cloned()).ok_or(format!("{name} needs a value"))?;
                parsed.options.insert(name[2..].to_owned(), value);
            }
            _ if a.starts_with("--") => return Err(format!("unknown option {name}\n{USAGE}")),
            _ => parsed.words.push(a.clone()),
        }
    }
    Ok(parsed)
}

impl Arguments {
    fn get(&self, name: &str) -> Option<&str> {
        self.options.get(name).map(String::as_str)
    }
}

pub fn expanded(path: &str) -> PathBuf {
    path.strip_prefix("~/").map_or_else(|| PathBuf::from(path), |rest| home().join(rest))
}

/// A link a terminal opens on click.
pub fn link(path: &Path) -> String {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mut url = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

// MARK: - Phones

struct Device {
    platform: Platform,
    serial: String,
    name: String,
    state: String,
    /// The system's version.
    os: String,
    sdk: u64,
    booted: bool,
}

fn adb_path() -> Result<PathBuf> {
    let on_path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).map(|d| d.join("adb")).collect::<Vec<_>>());
    let homes = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().filter_map(std::env::var_os).map(PathBuf::from);
    let sdks = homes.chain([home().join("Library/Android/sdk")]).map(|h| h.join("platform-tools/adb"));
    on_path.into_iter().flatten().chain(sdks).find(|p| p.is_file()).ok_or_else(|| {
        "adb not found: install it (`brew install --cask android-platform-tools`, or Android Studio) or set ANDROID_HOME".into()
    })
}

/// adb's answer; it also starts adb's server, which the helper talks to.
fn adb(args: &[&str]) -> Result<String> {
    let out = Command::new(adb_path()?).args(args).stdin(Stdio::null()).output().map_err(|e| format!("adb failed: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_owned();
    if out.status.success() {
        return Ok(text(&out.stdout));
    }
    let said = [text(&out.stderr), text(&out.stdout)].join("\n");
    Err(format!("adb {}: {}", args.iter().find(|a| !a.starts_with('-')).unwrap_or(&""), said.trim().lines().last().unwrap_or("failed")))
}

/// The lines of `adb devices` as (serial, state).
fn listed(text: &str) -> Vec<(String, String)> {
    text.lines()
        .skip_while(|l| !l.starts_with("List of devices"))
        .skip(1)
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            Some((words.next()?.to_owned(), words.next()?.to_owned()))
        })
        .collect()
}

fn devices() -> Result<Vec<Device>> {
    let iphones = crate::block_on(crate::ios::list()).unwrap_or_default();
    let mut found: Vec<Device> = iphones.iter().map(iphone).collect();
    if crate::sim::present() {
        found.extend(crate::sim::list().into_iter().map(|(serial, name, os)| Device {
            platform: Platform::Simulator, serial, name: format!("{name} (Simulator)"), state: "device".into(), os, sdk: MIN_IOS, booted: true,
        }));
    }
    match androids() {
        Ok(list) => found.extend(list),
        // A Mac that only tests iPhones needs no adb.
        Err(e) if found.is_empty() => return Err(format!("no iPhone on USB, and for Android: {e}")),
        Err(_) => {}
    }
    Ok(found)
}

fn iphone(v: &Value) -> Device {
    let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
    let state = if v["paired"] == false {
        "not trusted: unlock the iPhone and trust this Mac"
    } else if v["developer_mode"] == false {
        "not ready: Settings › Privacy & Security › Developer Mode, then restart the iPhone"
    } else {
        "device"
    };
    let major = text("os").split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
    let name = if text("name").is_empty() { text("udid") } else { text("name") };
    Device { platform: Platform::Ios, serial: text("udid"), name, state: state.into(), os: text("os"), sdk: major, booted: true }
}

fn androids() -> Result<Vec<Device>> {
    let mut found = Vec::new();
    for (serial, state) in listed(&adb(&["devices"])?) {
        let mut d = Device { platform: Platform::Android, name: serial.clone(), serial, state, os: String::new(), sdk: 0, booted: false };
        if d.state == "device"
            && let Ok(said) = adb(&["-s", &d.serial, "shell",
                "for p in ro.product.model ro.build.version.release ro.build.version.sdk sys.boot_completed; do echo \"$(getprop $p)\"; done"])
        {
            let v: Vec<&str> = said.lines().map(str::trim).collect();
            let at = |i: usize| v.get(i).copied().unwrap_or_default();
            // Two emulators are often one model.
            d.name = if d.serial.starts_with("emulator-") { format!("{} ({})", at(0), d.serial) } else { at(0).to_owned() };
            d.os = at(1).to_owned();
            d.sdk = at(2).parse().unwrap_or(0);
            d.booted = at(3) == "1";
        }
        found.push(d);
    }
    Ok(found)
}

fn picked(requested: Option<&str>, mut found: Vec<Device>) -> Result<Device> {
    let names = |l: &[Device]| l.iter().map(|d| format!("{} ({})", d.name, d.serial)).collect::<Vec<_>>().join(", ");
    if let Some(wanted) = requested {
        if let Some(i) = found.iter().position(|d| d.serial == wanted || d.name == wanted) {
            return Ok(found.swap_remove(i));
        }
        let all = names(&found);
        found.retain(|d| d.name.to_lowercase().contains(&wanted.to_lowercase()));
        return match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(format!("device '{wanted}' not found; known: {all}")),
            _ => Err(format!("device '{wanted}' matches several: {}; pass the serial", names(&found))),
        };
    }
    // A Simulator is meant only when it is named, or there is nothing else.
    if found.iter().any(|d| d.platform != Platform::Simulator) {
        found.retain(|d| d.platform != Platform::Simulator);
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err("no phone: plug in an iPhone, or an Android phone with USB debugging on, or start an emulator or a Simulator".into()),
        _ => Err(format!("pass --device: {}", names(&found))),
    }
}

fn resolve(a: &Arguments, flow: Option<&str>) -> Result<Device> {
    let env = std::env::var("ANYTAP_DEVICE").ok().filter(|v| !v.is_empty());
    let wanted = a.get("device").or(flow).map(str::to_owned).or(env);
    // A serial whose helper answers needs no look at the phone.
    if let Some(serial) = wanted.as_deref()
        && let Some(platform) = alive(serial)
    {
        let about = std::fs::read_to_string(socket(serial).with_extension("name")).unwrap_or_default();
        let (name, os) = about.split_once('\n').unwrap_or((serial, "?"));
        return Ok(Device { platform, serial: serial.into(), name: name.into(), state: "device".into(), os: os.into(), sdk: MIN_SDK, booted: true });
    }
    picked(wanted.as_deref(), devices()?)
}

/// The Android phone meant: its serial and name.
pub fn android_phone(requested: Option<&str>) -> Result<(String, String)> {
    let mut found = androids()?;
    if requested.is_none() {
        // An emulator has no Android Auto.
        found.retain(|d| !d.serial.starts_with("emulator-"));
    }
    let d = picked(requested, found)?;
    match missing(&d) {
        Some(why) => Err(why),
        None => Ok((d.serial, d.name)),
    }
}

fn missing(d: &Device) -> Option<String> {
    if d.platform == Platform::Ios {
        // One before iOS 26 goes through the runner, which says what it needs.
        return (d.state != "device").then(|| format!("{} is {}", d.name, d.state));
    }
    if d.platform == Platform::Simulator {
        return None;
    }
    if d.state != "device" {
        return Some(format!("{} is {}: turn USB debugging on in Developer options, unlock the phone and accept this Mac", d.serial, d.state));
    }
    if d.sdk < MIN_SDK {
        return Some(format!("Android 10 or later is needed ({} has {})", d.name, d.os));
    }
    (!d.booted).then(|| format!("{} is still starting: wait", d.name))
}

// MARK: - Helper

fn socket(serial: &str) -> PathBuf {
    let safe: String = serial.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    cache().join(format!("{safe}.sock"))
}

fn ask(serial: &str, request: &Value, wait: Duration) -> Result<Value> {
    let gone = |e: std::io::Error| format!("the helper for {serial} stopped answering ({e}); run the command again");
    let mut stream = UnixStream::connect(socket(serial)).map_err(gone)?;
    let _ = stream.set_read_timeout(Some(wait));
    stream.write_all(format!("{request}\n").as_bytes()).map_err(gone)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).map_err(gone)?;
    serde_json::from_str(&answer).map_err(|_| format!("the helper for {serial} ended in the middle; run the command again"))
}

/// What the phone with a running helper is.
fn alive(serial: &str) -> Option<Platform> {
    let answer = ask(serial, &json!({"op": "ping"}), Duration::from_secs(3)).ok()?;
    match answer["platform"].as_str()? {
        "ios" if answer["simulator"] == true => Some(Platform::Simulator),
        "ios" => Some(Platform::Ios),
        _ => Some(Platform::Android),
    }
}

/// The helpers of `serial`, from the start of their command line.
fn pattern(serial: &str) -> String {
    format!("^[^ ]*anytap serve --udid {} --socket ", regex::escape(serial))
}

fn running(serial: &str) -> bool {
    Command::new("pgrep").args(["-f", &pattern(serial)]).output().is_ok_and(|o| o.status.success())
}

fn start(d: &Device) -> Result<()> {
    let serial = d.serial.as_str();
    if let Ok(answer) = ask(serial, &json!({"op": "ping"}), Duration::from_secs(3)) {
        if answer["version"] == env!("CARGO_PKG_VERSION") {
            return Ok(());
        }
        // One from before an update.
        stop(serial);
    }
    if running(serial) {
        return Err(format!("{serial} is busy: another run holds it (maybe another agent). Wait for it, or `anytap stop` only if it is yours"));
    }
    let dir = cache();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let path = socket(serial);
    if path.as_os_str().len() > 100 {
        return Err("the cache path is too long for a socket; set ANYTAP_CACHE to a shorter one".into());
    }
    let log = path.with_extension("log");
    let _ = std::fs::write(path.with_extension("name"), format!("{}\n{}", d.name, d.os));
    let open = || std::fs::File::create(&log).map_err(|e| format!("cannot write {}: {e}", log.display()));
    let output = open()?;
    let errors = output.try_clone().map_err(|e| e.to_string())?;
    let idle = std::env::var("ANYTAP_IDLE").unwrap_or_else(|_| "300".into());
    let mut helper = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .args(["serve", "--udid", serial, "--socket"])
        .arg(&path)
        .args(["--idle", &idle])
        .args(match d.platform {
            Platform::Android => Some("--android"),
            Platform::Simulator => Some("--simulator"),
            Platform::Ios => None,
        })
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        // A Ctrl-C ends this command, not the helper.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start the helper: {e}"))?;
    let started = Instant::now();
    loop {
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        if said.contains("SERVING") {
            return Ok(());
        }
        if let Some((_, why)) = said.split_once("NATIVE_FAILED ") {
            return Err(why.trim().to_owned());
        }
        if let Ok(Some(status)) = helper.try_wait() {
            return Err(format!("the helper ended before serving ({status}): {}", said.trim()));
        }
        if started.elapsed() > Duration::from_secs(if said.contains("DOWNLOADING") { 600 } else { 60 }) {
            let _ = helper.kill();
            return Err(format!("the helper did not serve in time; log {}", log.display()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stop(serial: &str) {
    let _ = ask(serial, &json!({"op": "stop"}), Duration::from_secs(5));
    let until = |seconds| {
        let end = Instant::now() + Duration::from_secs(seconds);
        while running(serial) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        !running(serial)
    };
    if !until(2) {
        let _ = Command::new("pkill").args(["-TERM", "-f", &pattern(serial)]).status();
        until(8);
    }
    let path = socket(serial);
    for more in ["log", "name", "labels.json"] {
        let _ = std::fs::remove_file(path.with_extension(more));
    }
    let _ = std::fs::remove_file(path);
}

// MARK: - Requests

/// Why these steps cannot run, before the first of them touches the phone.
fn refusal(platform: Platform, actions: &[Value], setup: &Map<String, Value>) -> Option<String> {
    let set = |v: &Value| !matches!(v, Value::Null | Value::Bool(false)) && *v != json!([]) && *v != json!({}) && *v != json!("");
    if let Some((key, _)) = setup.iter().find(|(k, v)| !SETUP.contains(&k.as_str()) && set(v)) {
        return Some(format!("setup.{key} is not available"));
    }
    actions.iter().enumerate().find_map(|(i, a)| {
        let kind = a["type"].as_str().unwrap_or_default();
        if let Some(on) = a["on"].as_str() {
            if !["ios", "android"].contains(&on) {
                return Some(format!("step {}: \"on\" is \"ios\" or \"android\"", i + 1));
            }
            if on != platform.name() {
                return None;
            }
        }
        if !ACTIONS.contains(&kind) {
            return Some(format!("step {}: '{kind}' is not available", i + 1));
        }
        if platform != Platform::Ios && IPHONE_ONLY.contains(&kind) {
            let other = if platform == Platform::Android { "on Android" } else { "here on a Simulator: `anytap simulator` does it" };
            return Some(format!("step {}: '{kind}' is not available {other}", i + 1));
        }
        let button = a["button"].as_str().unwrap_or_default();
        (platform == Platform::Android && kind == "press_button" && !ANDROID_BUTTONS.contains(&button))
            .then(|| format!("step {}: button '{button}' is not available on Android; it has {}", i + 1, ANDROID_BUTTONS.join(", ")))
    })
}

/// The keys the runner's press_key has.
const RUNNER_KEYS: [&str; 11] = ["backspace", "delete", "down", "enter", "escape", "left", "return", "right", "space", "tab", "up"];

/// The first step anytap cannot do on an iPhone with iOS `major`, and why; `true` when `anytap runner` (XCUITest)
/// does it, `false` when no engine does it on an iPhone.
fn engine_gap(major: u32, actions: &[Value]) -> Option<(String, bool)> {
    let touchless = major > 0 && major < crate::ios::TOUCH_IOS;
    actions.iter().enumerate().find_map(|(i, a)| {
        if a["on"].as_str().is_some_and(|on| on != "ios") {
            return None;
        }
        let n = i + 1;
        let kind = a["type"].as_str().unwrap_or_default();
        let button = a["button"].as_str().unwrap_or_default();
        let key = a["key"].as_str().unwrap_or_default();
        let untouched = |what: &str| {
            let runner = !(kind == "press_key" && !RUNNER_KEYS.contains(&key));
            let what = if what.is_empty() { format!("'{kind}'") } else { what.to_owned() };
            Some((format!("step {n}: {what} needs touch or keys, which iOS {major} does not take from a Mac (iOS {} does)", crate::ios::TOUCH_IOS), runner))
        };
        match kind {
            "shake" | "push_notification" => Some((
                format!("step {n}: '{kind}' runs on the Simulator only (`anytap simulator`): no iPhone service shakes it or delivers a push"),
                false,
            )),
            "lock" => Some((format!("step {n}: 'lock' ends what a flow can do (the next steps would wait for the passcode): lock the iPhone after it with `anytap lock`"), false)),
            "press_button" if button == "lock" => Some((format!("step {n}: button 'lock' ends what a flow can do: lock the iPhone after it with `anytap lock`"), false)),
            "set_permission" => Some((format!("step {n}: 'set_permission' resets a permission through XCUITest; no iPhone service does"), true)),
            "press_button" if ["siri", "action", "camera"].contains(&button) => {
                Some((format!("step {n}: button '{button}' is pressed through XCUITest; anytap has no way to it"), true))
            }
            "double_tap" | "key_combo" | "pinch" | "two_finger_tap" | "two_finger_drag" | "press_button" if touchless => untouched(""),
            "drag" if touchless && a["hold"].as_f64().unwrap_or(0.6) > 0.0 => untouched("a held 'drag'"),
            "dismiss_keyboard" if touchless && a["button"].is_null() => untouched("'dismiss_keyboard' without a button"),
            "press_key" if touchless && !["delete", "backspace"].contains(&key) => untouched(&format!("press_key '{key}'")),
            kind if touchless && SERVICES_FROM_27.contains(&kind) => Some((
                format!("step {n}: '{kind}' is a service iOS {major} answers without acting on it (iOS {} acts)", crate::ios::TOUCH_IOS),
                true,
            )),
            _ => None,
        }
    })
}

/// The steps whose service answers but does nothing before iOS 27: iOS 26.2 lists `devicecontrol` and reports a
/// turn as done, but stays upright (measured).
const SERVICES_FROM_27: [&str; 1] = ["orientation"];

/// The first number of the iPhone's iOS, 0 when unknown.
fn ios_major(d: &Device) -> u32 {
    d.os.split('.').next().and_then(|m| m.trim().parse().ok()).unwrap_or(0)
}

/// What to do with steps the engine cannot take: an error, or `true` when the whole request is the runner's.
fn hand_off(d: &Device, actions: &[Value]) -> Result<bool> {
    if d.platform != Platform::Ios {
        return Ok(false);
    }
    let Some((why, runner)) = engine_gap(ios_major(d), actions) else { return Ok(false) };
    if !runner {
        return Err(why);
    }
    if crate::sim::developer_dir().is_err() {
        return Err(format!("{why}: `anytap runner` does it, with Xcode, which this Mac has not got"));
    }
    eprintln!("RUNNER {why}: the whole request runs with `anytap runner` (Xcode)");
    Ok(true)
}

/// How long a request may take: each step's timeout and pauses.
fn budget(actions: &[Value], base: f64) -> Duration {
    let steps: f64 = actions
        .iter()
        .map(|a| a["timeout"].as_f64().unwrap_or(6.0).max(0.0) + a["seconds"].as_f64().unwrap_or(0.0).max(0.0))
        .sum();
    Duration::from_secs_f64((base + steps).min(86_400.0))
}

/// A name a step gave, as one file name.
pub fn file_name(name: &str) -> String {
    let safe = name.replace(['/', '\\', '\0'], "-");
    if matches!(safe.as_str(), "" | "." | "..") { "shot".into() } else { safe }
}

/// Moves the pictures and dumps out of an answer into `dir`: their paths.
fn saved(answer: &mut Value, dir: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let failed = |p: &Path, e: std::io::Error| format!("cannot write {}: {e}", p.display());
    let (mut shots, mut dumps) = (Vec::new(), Vec::new());
    for shot in answer["screenshots"].as_array().into_iter().flatten() {
        let name = file_name(shot["name"].as_str().unwrap_or("shot"));
        let path = dir.join(if name.to_lowercase().ends_with(".png") { name } else { format!("{name}.png") });
        let png = base64::engine::general_purpose::STANDARD
            .decode(shot["png"].as_str().unwrap_or_default())
            .map_err(|e| format!("a screenshot came broken: {e}"))?;
        std::fs::write(&path, png).map_err(|e| failed(&path, e))?;
        shots.push(path);
    }
    answer["screenshots"] = json!(shots);
    let mut keep = |result: &mut Value| -> Result<()> {
        let Some(nodes) = result.as_object_mut().and_then(|r| r.remove("nodes")) else { return Ok(()) };
        let name = result["name"].as_str().map_or_else(|| format!("step-{:02}", result["step"].as_u64().unwrap_or(0)), file_name);
        let path = dir.join(format!("{name}-ui.json"));
        std::fs::write(&path, format!("{nodes:#}\n")).map_err(|e| failed(&path, e))?;
        result["path"] = json!(path);
        dumps.push(path);
        Ok(())
    };
    for result in answer.get_mut("results").and_then(Value::as_array_mut).into_iter().flatten() {
        keep(result)?;
    }
    if let Some(result) = answer.get_mut("result") {
        keep(result)?;
    }
    if let Some(a) = answer.as_object_mut() {
        a.remove("trail");
    }
    Ok((shots, dumps))
}

fn notes(answer: &Value) -> String {
    let mut notes = String::new();
    if let Some(taps) = answer["dismissed"].as_array().filter(|l| !l.is_empty()) {
        let taps: Vec<String> = taps
            .iter()
            .map(|t| format!("{} → {}", t["title"].as_str().unwrap_or_default(), t["tapped"].as_str().unwrap_or_default()))
            .collect();
        notes += &format!(" dismissed={}", json!(taps));
    }
    if let Some(e) = answer["log_error"].as_str() {
        notes += &format!(" log_error={e}");
    }
    let results: Vec<&Value> = match answer["results"].as_array() {
        Some(l) => l.iter().collect(),
        None => answer.get("result").into_iter().collect(),
    };
    let of = |wanted: &dyn Fn(&Value) -> bool, key: &str| -> String {
        let names: Vec<String> = results.iter().filter(|r| wanted(r)).map(|r| crate::screen::plain(&r[key])).collect();
        names.join(",")
    };
    let moving = of(&|r| r["stable"] == false, "screenshot");
    if !moving.is_empty() {
        notes += &format!(" unsettled={moving}");
    }
    for r in &results {
        if let (Some(from), Some(to)) = (r["from"].as_str(), r["to"].as_str()) {
            notes += &format!(" changed={}→{}", json!(from.trim_end_matches('|')), json!(to.trim_end_matches('|')));
        }
    }
    let skipped: Vec<String> = results
        .iter()
        .filter(|r| r["optional_missing"] == true)
        .map(|r| if r["step"].is_null() { "1".into() } else { r["step"].to_string() })
        .collect();
    if !skipped.is_empty() {
        notes += &format!(" skipped_optional={}", skipped.join(","));
    }
    notes
}

fn read_labels(answer: &Value) -> Vec<String> {
    answer["labels"].as_array().into_iter().flatten().map(crate::screen::plain).collect()
}

fn label_report(serial: &str, labels: &[String], mode: &str) -> String {
    let path = socket(serial).with_extension("labels.json");
    let before: Option<Vec<String>> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let _ = std::fs::write(&path, json!(labels).to_string());
    match (mode, before) {
        ("none", _) => String::new(),
        ("changed", Some(before)) => {
            let added: Vec<_> = labels.iter().filter(|l| !before.contains(l)).collect();
            let gone: Vec<_> = before.iter().filter(|l| !labels.contains(l)).collect();
            format!(" labels_added={} labels_gone={}", json!(added), json!(gone))
        }
        _ => format!(" labels={}", json!(labels)),
    }
}

// MARK: - Commands

/// The exit code.
pub fn run(args: &[String]) -> Result<i32> {
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return Ok(0);
        }
        Some("--version") => {
            println!("anytap {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        Some("amplitude") => return crate::amplitude::run(&args[1..]),
        Some("auto") => return crate::auto::run(&args[1..]),
        Some("simulator") => return crate::simulator::main(&args[1..]),
        Some("evidence") => return crate::evidence::run(&args[1..]),
        Some("review") => return crate::review::main(&args[1..]),
        Some("report") => return crate::report::main(&args[1..]),
        Some("map") => return crate::uimap::main(&args[1..]),
        Some("clean") => return crate::clean::main(&args[1..]),
        Some("tools") => return crate::tools::main(&args[1..]),
        Some("runner") => return crate::runner::main(&args[1..]),
        Some("carplay") => return crate::carplay::main(&args[1..]),
        Some("update") => return crate::update::run(&args[1..]),
        Some("setup") => return setup(args.iter().any(|a| a == "--uninstall"), args.iter().any(|a| a == "--refresh")),
        _ => {}
    }
    let name = args[0].as_str();
    let known = ["do", "devices", "check", "serve", "status", "stop", "lock"].contains(&name);
    let parsed = arguments(&args[usize::from(known)..])?;
    if let Some(wanted) = parsed.get("device").filter(|w| name != "devices" && (*w == "all" || w.contains(','))) {
        return fan_out(args, wanted);
    }
    if known { command(name, &parsed) } else { flow(&parsed) }
}

fn command(name: &str, a: &Arguments) -> Result<i32> {
    let mut actions = Vec::new();
    let mut several = false;
    if name == "devices" {
        for d in devices()? {
            let engine = if by_runner(&d) { " engine=runner" } else { "" };
            println!("{} name={} {}={} state={}{engine}", d.serial, d.name, d.platform.name(), if d.os.is_empty() { "?" } else { &d.os }, d.state);
        }
        return Ok(0);
    }
    if name == "do" {
        let [text] = &a.words[..] else { return Err(USAGE.into()) };
        let parsed: Value = serde_json::from_str(text).map_err(|e| format!("the action is not JSON: {e}"))?;
        several = parsed.is_array();
        actions = parsed.as_array().cloned().unwrap_or_else(|| vec![parsed]);
        if actions.is_empty() {
            return Err("no action given".into());
        }
        guard::check_actions(&actions)?;
        if let Some((step, label)) = guard::risky_step(&actions) {
            return Err(format!("step {step}: '{label}' looks destructive; send it alone or add \"confirm\": true"));
        }
    } else if !a.words.is_empty() {
        return Err(USAGE.into());
    }
    let d = resolve(a, None)?;
    if by_runner(&d) && missing(&d).is_none() {
        return runner_command(name, a, &d, &actions, several);
    }
    if name == "do" && missing(&d).is_none() && hand_off(&d, &actions)? {
        return runner_command(name, a, &d, &actions, several);
    }
    match name {
        "check" => {
            println!("device={} id={} {}={} state={}", d.name, d.serial, d.platform.name(), d.os, d.state);
            println!("serving={}", if alive(&d.serial).is_some() { "yes" } else { "no" });
            return Ok(match missing(&d) {
                Some(why) => {
                    println!("CHECK missing: {why}");
                    1
                }
                None => {
                    println!("CHECK OK");
                    0
                }
            });
        }
        "status" => {
            println!("{} device={}", if alive(&d.serial).is_some() { "SERVING" } else { "IDLE" }, d.name);
            return Ok(0);
        }
        "stop" => {
            stop(&d.serial);
            println!("STOPPED device={}", d.name);
            return Ok(0);
        }
        _ => {}
    }
    if let Some(why) = missing(&d).or_else(|| refusal(d.platform, &actions, &Map::new())) {
        return Err(why);
    }
    if let Some(app) = a.get("app") {
        // The other phone's steps are passed over.
        let own = actions.iter_mut().find(|a| a["on"].as_str().is_none_or(|on| on == d.platform.name()));
        if let Some(first) = own.filter(|a| a.get("app").is_none()) {
            first["app"] = json!(app);
        }
    }
    own_home(d.platform, &mut actions);
    if let Some(apk) = a.get("install") {
        install(&d, apk)?;
    }
    if let Err(e) = start(&d) {
        return match no_native(&d, &e) {
            true => runner_command(name, &Arguments { options: a.options.clone().into_iter().filter(|(k, _)| k != "install").collect(), ..a.clone() }, &d, &actions, several),
            false => Err(e),
        };
    }
    match name {
        "serve" => {
            println!("SERVING device={} address={}", d.name, socket(&d.serial).display());
            Ok(0)
        }
        "lock" => {
            let answer = ask(&d.serial, &json!({"op": "lock"}), Duration::from_secs(15))?;
            stop(&d.serial);
            match answer["error"].as_str() {
                Some(e) => Err(e.to_owned()),
                None => {
                    println!("LOCKED device={}", d.name);
                    Ok(0)
                }
            }
        }
        _ => run_do(&d, a, &actions, several),
    }
}

fn install(d: &Device, package: &str) -> Result<()> {
    let path = expanded(package);
    if !path.exists() {
        return Err(format!("{} does not exist", path.display()));
    }
    let apk = path.extension().is_some_and(|e| e == "apk");
    match d.platform {
        Platform::Ios | Platform::Simulator if apk => Err("an .apk is for Android; an iPhone takes an .ipa or .app".into()),
        Platform::Ios => crate::block_on(crate::ios::install(&d.serial, &path)),
        Platform::Simulator => crate::block_on(crate::sim::install(&d.serial, &path)),
        Platform::Android if !apk => Err("Android takes an .apk".into()),
        Platform::Android => adb(&["-s", &d.serial, "install", "-r", &path.to_string_lossy()]).map(|_| ()),
    }
}

/// The Home Screen is "home" on both.
fn home_id(platform: Platform, id: &str) -> &str {
    match (platform, id) {
        (Platform::Ios | Platform::Simulator, "home") => "com.apple.springboard",
        (Platform::Android, "com.apple.springboard") => "home",
        _ => id,
    }
}

fn own_home(platform: Platform, actions: &mut [Value]) {
    for a in actions {
        if let Some(id) = a["app"].as_str().map(|id| home_id(platform, id).to_owned()) {
            a["app"] = json!(id);
        }
    }
}

/// The same command on several phones at once: `--device a,b`, or `all`.
fn fan_out(args: &[String], wanted: &str) -> Result<i32> {
    let ids: Vec<String> = if wanted == "all" {
        devices()?.iter().filter(|d| missing(d).is_none()).map(|d| d.serial.clone()).collect()
    } else {
        wanted.split(',').map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect()
    };
    if ids.is_empty() {
        return Err("no phone is ready".into());
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut rest = Vec::new();
    // Each phone's pictures go to a folder of its own.
    let mut out = None;
    let mut skip = false;
    for (i, a) in args.iter().enumerate() {
        if skip {
            skip = false;
        } else if a == "--device" || a == "--out" {
            skip = true;
            if a == "--out" {
                out = args.get(i + 1).cloned();
            }
        } else if let Some(dir) = a.strip_prefix("--out=") {
            out = Some(dir.to_owned());
        } else if !a.starts_with("--device=") {
            rest.push(a.clone());
        }
    }
    let run = |id: &String| {
        let mut command = Command::new(&me);
        command.args(&rest).args(["--device", id]);
        if let Some(out) = &out {
            command.arg("--out").arg(Path::new(out).join(file_name(id)));
        }
        command.spawn()
    };
    let started: Vec<_> = ids.iter().map(run).collect();
    let mut worst = 0;
    for child in started {
        let code = child.and_then(|mut c| c.wait()).map_err(|e| e.to_string())?.code().unwrap_or(1);
        worst = worst.max(code);
    }
    Ok(worst)
}

// MARK: - Skill

/// The folder this program came in: engines/ and skills/ are beside bin/.
pub fn package() -> Result<PathBuf> {
    let me = std::env::current_exe().and_then(std::fs::canonicalize).map_err(|e| e.to_string())?;
    let found = me.ancestors().skip(1).take(6).find(|d| d.join("skills/anytap/SKILL.md").is_file());
    let own = std::env::var_os("ANYTAP_HOME").map(PathBuf::from);
    own.or(found.map(Path::to_owned)).ok_or("anytap's other files are not beside it: reinstall it".into())
}

/// Where each agent looks for skills, if it is on this Mac.
const AGENTS: [(&str, &str, &str); 5] = [
    ("Claude Code", ".claude", ".claude/skills"),
    ("Codex", ".codex", ".codex/skills"),
    ("Antigravity", ".gemini/config", ".gemini/config/skills"),
    ("Gemini CLI", ".gemini", ".gemini/skills"),
    ("Cursor", ".cursor", ".cursor/skills"),
];
/// A skill folder with this file is anytap's to replace.
const MARK: &str = ".anytap";

pub fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn setup(uninstall: bool, refresh: bool) -> Result<i32> {
    let source = package()?.join("skills");
    let mut skills: Vec<_> = std::fs::read_dir(&source).map_err(|e| format!("{}: {e}", source.display()))?.flatten().collect();
    skills.retain(|s| s.path().join("SKILL.md").is_file());
    let mut found = false;
    for (agent, there, dir) in AGENTS {
        if !home().join(there).is_dir() {
            continue;
        }
        found = true;
        for skill in &skills {
            let target = home().join(dir).join(skill.file_name());
            let shown = format!("{agent}: {}", target.display());
            let failed = |e: std::io::Error| format!("{shown}: {e}");
            if refresh && !target.join(MARK).is_file() {
                continue;
            }
            if target.is_symlink() || (target.exists() && !target.join(MARK).is_file()) {
                println!("KEPT {shown} (not anytap's)");
                continue;
            }
            if target.exists() {
                std::fs::remove_dir_all(&target).map_err(failed)?;
                if uninstall {
                    println!("REMOVED {shown}");
                }
            }
            if !uninstall {
                copy(&skill.path(), &target).and_then(|()| std::fs::write(target.join(MARK), "")).map_err(failed)?;
                println!("INSTALLED {shown}");
            }
        }
    }
    if !found {
        println!("No Claude Code, Codex, Antigravity, Gemini CLI or Cursor on this Mac.");
    }
    Ok(0)
}

fn run_do(d: &Device, a: &Arguments, actions: &[Value], several: bool) -> Result<i32> {
    let mode = a.get("labels").unwrap_or("all");
    if !["all", "changed", "none"].contains(&mode) {
        return Err("--labels is all, changed or none".into());
    }
    let mut request = if several { json!({"op": "actions", "actions": actions}) } else { json!({"op": "action", "action": actions[0]}) };
    if let Some(prompts) = a.get("prompt-labels") {
        request["optional_permission_labels"] = json!(guard::parse_prompt_labels(prompts)?);
    }
    let out = a.get("out").map_or_else(|| cache().join("do").join(file_name(&d.serial)), expanded);
    let mut log = None;
    if a.log {
        std::fs::create_dir_all(&out).map_err(|e| format!("cannot make {}: {e}", out.display()))?;
        let path = std::path::absolute(out.join("app.log")).map_err(|e| e.to_string())?;
        request["log"] = json!(path);
        log = Some(path);
    }
    let mut answer = ask(&d.serial, &request, budget(actions, 30.0))?;
    let (shots, dumps) = saved(&mut answer, &out)?;
    let pass = answer["status"] == "pass";
    let mut line = String::from(if pass { "PASS" } else { "FAIL" });
    if several {
        line += &format!(" actions={}", actions.len());
        if let Some(step) = answer["step"].as_u64().filter(|_| !pass) {
            let kind = actions.get(step as usize - 1).and_then(|a| a["type"].as_str()).unwrap_or("?");
            line += &format!(" step={step} type={kind}");
        }
    } else {
        line += &format!(" {}", actions[0]["type"].as_str().unwrap_or_default());
    }
    if let Some(e) = answer["error"].as_str() {
        line += &format!(" error={e}");
    }
    let links = |l: &[PathBuf]| l.iter().map(|p| link(p)).collect::<Vec<_>>().join(",");
    if !shots.is_empty() {
        line += &format!(" screenshot{}={}", if shots.len() > 1 { "s" } else { "" }, links(&shots));
    }
    if !dumps.is_empty() {
        line += &format!(" ui={}", links(&dumps));
    }
    if let Some(log) = log {
        line += &format!(" log={}", link(&log));
    }
    println!("{line}{}{}", notes(&answer), label_report(&d.serial, &read_labels(&answer), mode));
    Ok(i32::from(!pass))
}

fn flow(a: &Arguments) -> Result<i32> {
    let [path] = &a.words[..] else { return Err(USAGE.into()) };
    let started = Instant::now();
    let path = std::fs::canonicalize(expanded(path)).map_err(|e| format!("{path}: {e}"))?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let spec: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    if spec["version"] != 1 {
        return Err("flow version must be 1".into());
    }
    let app = &spec["app"];
    let mut actions = spec["actions"].as_array().cloned().unwrap_or_default();
    let setup = spec["setup"].as_object().cloned().unwrap_or_default();
    guard::check_actions(&actions)?;
    if let Some(entries) = setup.get("optional_permission_labels") {
        guard::prompt_entries(entries)?;
    }
    if spec.get("expect_log").is_some() || spec.get("expect_no_log").is_some() {
        return Err("expect_log is not available".into());
    }
    let d = resolve(a, app["device"].as_str())?;
    let keys = if d.platform == Platform::Android { ["android", "package"] } else { ["ios", "bundle_id"] };
    let other = app["bundle_id"].as_str().or(app["package"].as_str());
    let id = keys.iter().find_map(|k| app[*k].as_str()).or(other).ok_or(format!("the flow needs app.{}", keys[0]))?;
    let id = home_id(d.platform, id);
    own_home(d.platform, &mut actions);
    if let Some(why) = missing(&d) {
        return Err(why);
    }
    // The runner takes what it can do itself (appearance, pinch, …).
    if by_runner(&d) {
        return runner_flow(a, &path, &spec, id, &actions, &d, false);
    }
    if hand_off(&d, &actions)? {
        return runner_flow(a, &path, &spec, id, &actions, &d, false);
    }
    if let Some(why) = refusal(d.platform, &actions, &setup) {
        return Err(why);
    }
    let install_path = a.get("install").or(app["install_path"].as_str().filter(|p| !p.is_empty()));
    if let Some(apk) = install_path {
        install(&d, apk)?;
    }
    if let Err(e) = start(&d) {
        return match no_native(&d, &e) {
            true => runner_flow(a, &path, &spec, id, &actions, &d, install_path.is_some()),
            false => Err(e),
        };
    }
    let name = file_name(spec["name"].as_str().unwrap_or(&path.file_stem().unwrap_or_default().to_string_lossy()));
    let folder = path.parent().unwrap_or(Path::new("/"));
    let project = app["project_root"].as_str().map_or_else(|| folder.to_owned(), expanded);
    let root = a.get("artifacts-root").map_or_else(|| project.join("build/anytap"), expanded);
    prune(&root);
    let artifacts = root.join(&name).join(format!("{}-{}", timestamp(), file_name(&d.serial)));
    let request = json!({"op": "flow", "flow": {"app": {"bundle_id": id}, "setup": setup, "actions": actions}});
    let mut request = request;
    if a.log {
        std::fs::create_dir_all(&artifacts).map_err(|e| format!("cannot make {}: {e}", artifacts.display()))?;
        let log = std::path::absolute(artifacts.join("app.log")).map_err(|e| e.to_string())?;
        request["log"] = json!(log);
    }
    let mut report = ask(&d.serial, &request, budget(&actions, 60.0))?;
    let (shots, _) = saved(&mut report, &artifacts)?;
    let pass = report["status"] == "pass";
    let seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    for (key, value) in [
        ("task", json!(name)),
        ("device", json!(d.name)),
        ("udid", json!(d.serial)),
        ("platform", json!(d.platform.name())),
        ("os", json!(d.os)),
        ("session", json!(a.get("session").map(str::to_owned).or_else(|| std::env::var("ANYTAP_SESSION").ok()).unwrap_or_default())),
        ("total_seconds", json!(seconds)),
        ("artifacts", json!(artifacts)),
    ] {
        report[key] = value;
    }
    if let Some(expect) = spec.get("expect") {
        report["expect"] = expect.clone();
    }
    let mut tail = notes(&report);
    let step = report["step"].as_str().unwrap_or_default().to_owned();
    let run = crate::evidence::Run {
        spec: &spec, root: &project, task: &name, device: &d.name, before: a.before, passed: pass, step: &step, shots: &shots, video: None,
    };
    // A run keeps its result when it cannot be filed.
    match crate::evidence::file(&run) {
        Ok(Some(filed)) => {
            tail += &format!(" evidence={}", link(&filed.dir));
            report["evidence"] = json!(filed.dir);
            report["evidence_shots"] = json!(filed.shots);
            if pass && a.get("artifacts-root").is_none() {
                let filed: Vec<PathBuf> = shots
                    .iter()
                    .filter(|s| s.file_stem().is_some_and(|n| filed.shots.contains_key(&*n.to_string_lossy())))
                    .cloned()
                    .collect();
                crate::evidence::tidy(&artifacts, &filed);
            }
        }
        Ok(None) => {}
        Err(e) => tail += &format!(" evidence_error={e}"),
    }
    let metrics = artifacts.join("metrics.json");
    std::fs::write(&metrics, format!("{report:#}\n")).map_err(|e| format!("cannot write {}: {e}", metrics.display()))?;
    let tail = format!("{tail} artifacts={}", link(&artifacts));
    if a.json {
        println!("{report:#}");
    } else if pass {
        println!("PASS task={name} device={} total={seconds}s{tail}", d.name);
    } else {
        eprintln!(
            "FAIL task={name} device={} step={} error={}{tail}",
            d.name,
            report["step"].as_str().unwrap_or("?"),
            report["error"].as_str().unwrap_or("?")
        );
    }
    Ok(i32::from(!pass))
}

// MARK: - Older iPhones

/// An iPhone before iOS 26 has not got the services anytap reads and touches through: Xcode's XCUITest runner
/// (runner.rs) takes the same command and the same JSON instead.
fn by_runner(d: &Device) -> bool {
    d.platform == Platform::Ios && d.sdk > 0 && d.sdk < MIN_IOS
}

/// Whether the helper failed only because the iPhone has not got those services.
fn no_native(d: &Device, error: &str) -> bool {
    d.platform == Platform::Ios && error.contains(crate::ios::NO_NATIVE)
}

fn no_xcode(d: &Device) -> Option<String> {
    crate::sim::developer_dir().is_err().then(|| {
        format!(
            "{} has iOS {}: anytap drives iOS {MIN_IOS} and later by itself, and an older iPhone through Xcode's XCUITest, \
             which needs Xcode on this Mac: install Xcode, or update the iPhone",
            d.name, d.os
        )
    })
}

/// The steps for the runner: those for an Android phone are left out, and "on" with them.
fn for_runner(actions: &[Value]) -> Vec<Value> {
    let mine = actions.iter().filter(|a| a["on"].as_str().is_none_or(|on| on == "ios"));
    mine.map(|a| {
        let mut a = a.clone();
        if let Some(a) = a.as_object_mut() {
            a.remove("on");
        }
        a
    })
    .collect()
}

/// The arguments `anytap runner` takes for a command.
fn runner_arguments(name: &str, a: &Arguments, d: &Device, actions: &[Value], several: bool) -> Result<Vec<String>> {
    let mut args = vec![name.to_owned()];
    if name == "do" {
        if a.log {
            return Err(format!("--log is not available on iOS before {MIN_IOS}: `anytap runner log start --app <id>` keeps the app's log"));
        }
        let steps = for_runner(actions);
        let Some(first) = steps.first() else { return Err("no step is for an iPhone".into()) };
        args.push(if several { json!(steps) } else { first.clone() }.to_string());
        for key in ["app", "out", "labels", "prompt-labels"] {
            if let Some(value) = a.get(key) {
                args.extend([format!("--{key}"), value.to_owned()]);
            }
        }
    }
    args.extend(["--device".into(), d.serial.clone()]);
    Ok(args)
}

fn runner_command(name: &str, a: &Arguments, d: &Device, actions: &[Value], several: bool) -> Result<i32> {
    if name == "check" {
        println!("device={} id={} ios={} engine=runner (XCUITest: anytap reads iOS {MIN_IOS} and later itself)", d.name, d.serial, d.os);
        if let Some(why) = no_xcode(d) {
            println!("CHECK missing: {why}");
            return Ok(1);
        }
    } else if let Some(why) = no_xcode(d).filter(|_| !["status", "stop"].contains(&name)) {
        return Err(why);
    }
    let args = runner_arguments(name, a, d, actions, several)?;
    if let Some(apk) = a.get("install") {
        install(d, apk)?;
    }
    crate::runner::main(&args)
}

/// The flow as the runner reads it: the app by `bundle_id`, its own steps, and the folders this flow's would be.
fn runner_spec(spec: &Value, path: &Path, id: &str, actions: &[Value], installed: bool) -> Value {
    let mut spec = spec.clone();
    if !spec["app"].is_object() {
        spec["app"] = json!({});
    }
    spec["app"]["bundle_id"] = json!(id);
    if spec["app"]["project_root"].as_str().is_none() {
        spec["app"]["project_root"] = json!(path.parent().unwrap_or(Path::new("/")));
    }
    if installed && let Some(app) = spec["app"].as_object_mut() {
        app.remove("install_path");
    }
    if spec["name"].as_str().is_none_or(str::is_empty) {
        spec["name"] = json!(path.file_stem().unwrap_or_default().to_string_lossy());
    }
    spec["actions"] = json!(for_runner(actions));
    spec
}

fn runner_flow(a: &Arguments, path: &Path, spec: &Value, id: &str, actions: &[Value], d: &Device, installed: bool) -> Result<i32> {
    if let Some(why) = no_xcode(d) {
        return Err(why);
    }
    let spec = runner_spec(spec, path, id, actions, installed);
    let dir = cache().join("runner-flows");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let copy = dir.join(format!("{}-{}.json", file_name(&d.serial), std::process::id()));
    std::fs::write(&copy, format!("{spec:#}\n")).map_err(|e| format!("cannot write {}: {e}", copy.display()))?;
    let project = spec["app"]["project_root"].as_str().map_or_else(|| PathBuf::from("/"), expanded);
    let root = a.get("artifacts-root").map_or_else(|| project.join("build/anytap"), expanded);
    let mut args = vec![copy.to_string_lossy().into_owned(), "--device".into(), d.serial.clone()];
    args.extend(["--artifacts-root".into(), root.to_string_lossy().into_owned()]);
    if let Some(apk) = a.get("install").filter(|_| !installed) {
        args.extend(["--install".into(), apk.to_owned()]);
    }
    if let Some(session) = a.get("session") {
        args.extend(["--session".into(), session.to_owned()]);
    }
    for (on, flag) in [(a.before, "--before"), (a.log, "--app-log"), (a.json, "--json")] {
        if on {
            args.push(flag.into());
        }
    }
    let code = crate::runner::main(&args);
    let _ = std::fs::remove_file(&copy);
    code
}

fn timestamp() -> String {
    Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or_else(|| std::process::id().to_string(), |s| s.trim().to_owned())
}

/// Removes this tool's own runs older than ANYTAP_KEEP_DAYS (3).
fn prune(root: &Path) {
    let days: f64 = std::env::var("ANYTAP_KEEP_DAYS").ok().and_then(|d| d.parse().ok()).unwrap_or(3.0);
    let age = Duration::from_secs_f64((days * 86_400.0).clamp(0.0, 1e9));
    let entries = |p: &Path| std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let ours = regex::Regex::new(r"^\d{8}-\d{6}-").expect("a regex");
    for run in entries(root).iter().flat_map(|task| entries(task)) {
        let named = run.file_name().is_some_and(|n| ours.is_match(&n.to_string_lossy()));
        // metrics.json is what a run of ours leaves.
        let written = run.join("metrics.json").metadata().and_then(|m| m.modified());
        let old = written.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d > age));
        if named && old && !run.is_symlink() {
            let _ = std::fs::remove_dir_all(&run);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(serial: &str, name: &str) -> Device {
        Device { platform: Platform::Android, serial: serial.into(), name: name.into(), state: "device".into(), os: "15".into(), sdk: 35, booted: true }
    }

    #[test]
    fn a_device_is_named_by_serial_name_or_an_unshared_part_of_it() {
        let all = || vec![device("A1", "Pixel 8"), device("emulator-5554", "Pixel 9 (emulator-5554)")];
        assert_eq!(picked(Some("A1"), all()).map(|d| d.serial), Ok("A1".into()));
        assert_eq!(picked(Some("pixel 9"), all()).map(|d| d.serial), Ok("emulator-5554".into()));
        assert!(picked(Some("pixel"), all()).is_err());
        assert!(picked(None, all()).is_err());
        assert!(picked(None, Vec::new()).is_err());
        assert_eq!(picked(None, vec![device("A1", "x")]).map(|d| d.serial), Ok("A1".into()));
        let text = "* daemon started *\nList of devices attached\nA1\tunauthorized\nB2\tdevice\n\n";
        assert_eq!(listed(text), [("A1".into(), "unauthorized".into()), ("B2".into(), "device".into())]);
    }

    #[test]
    fn a_phone_that_is_not_ready_says_what_to_do() {
        assert!(missing(&device("A", "x")).is_none());
        assert!(missing(&Device { state: "unauthorized".into(), ..device("A", "x") }).unwrap().contains("USB debugging"));
        assert!(missing(&Device { sdk: 28, ..device("A", "x") }).unwrap().contains("Android 10"));
        // An older iPhone goes through the runner.
        let old = iphone(&json!({"udid": "U", "name": "", "os": "18.5", "paired": true}));
        assert!(missing(&old).is_none() && by_runner(&old));
        assert!(!by_runner(&iphone(&json!({"udid": "U", "os": "26.2"}))) && !by_runner(&iphone(&json!({"udid": "U"}))));
        assert!(missing(&iphone(&json!({"udid": "U", "os": "27.0", "developer_mode": false}))).unwrap().contains("Developer Mode"));
        assert!(missing(&Device { booted: false, ..device("A", "x") }).unwrap().contains("starting"));
    }

    #[test]
    fn what_android_cannot_do_is_refused_before_anything_runs() {
        let setup = Map::new();
        assert!(refusal(Platform::Android, &[json!({"type": "wait"}), json!({"type": "pinch"})], &setup).unwrap().contains("step 2"));
        assert!(refusal(Platform::Android, &[json!({"type": "press_button", "button": "siri"})], &setup).is_some());
        let fine = [json!({"type": "press_button", "button": "back"}), json!({"type": "type_text", "text": "Xin chào"})];
        assert_eq!(refusal(Platform::Android, &fine, &setup), None);
        let other = [json!({"type": "pinch", "on": "ios"})];
        assert_eq!(refusal(Platform::Android, &other, &setup), None);
        assert_eq!(refusal(Platform::Ios, &other, &setup), None);
        assert!(refusal(Platform::Ios, &[json!({"type": "shake"})], &setup).is_some());
        let sim = refusal(Platform::Simulator, &[json!({"type": "set_location", "latitude": 1, "longitude": 2})], &setup);
        assert!(sim.unwrap().contains("anytap simulator"));
        assert_eq!((home_id(Platform::Ios, "home"), home_id(Platform::Android, "a.b")), ("com.apple.springboard", "a.b"));
        let dark = json!({"appearance": "dark"});
        assert!(refusal(Platform::Android, &[], dark.as_object().unwrap()).unwrap().contains("appearance"));
    }

    #[test]
    fn arguments_and_names_are_read_as_meant() {
        let args = |l: &[&str]| arguments(&l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        let a = args(&["flow.json", "--device", "A1", "--session=s", "--json"]).unwrap();
        assert_eq!((a.words.as_slice(), a.get("device"), a.get("session"), a.json), (&["flow.json".to_owned()][..], Some("A1"), Some("s"), true));
        assert!(args(&["--device"]).is_err() && args(&["--record"]).is_err());
        assert_eq!(file_name("../a"), "..-a");
        assert_eq!(link(Path::new("/nope/a b")), "file:///nope/a%20b");
    }

    #[test]
    fn an_older_iphone_gets_the_same_command_through_the_runner() {
        let d = iphone(&json!({"udid": "U", "name": "Old", "os": "18.5"}));
        let steps = [json!({"type": "tap_label", "label": "A", "on": "ios"}), json!({"type": "wait", "on": "android"})];
        let a = arguments(&["--app".into(), "com.apple.Preferences".into(), "--labels".into(), "changed".into()]).unwrap();
        let args = runner_arguments("do", &a, &d, &steps, true).unwrap();
        assert_eq!(args[0], "do");
        assert_eq!(serde_json::from_str::<Value>(&args[1]).unwrap(), json!([{"type": "tap_label", "label": "A"}]));
        assert_eq!(args[2..], ["--app", "com.apple.Preferences", "--labels", "changed", "--device", "U"]);
        let logged = Arguments { log: true, ..Arguments::default() };
        assert!(runner_arguments("do", &logged, &d, &steps, true).is_err());
        assert_eq!(runner_arguments("status", &Arguments::default(), &d, &[], false).unwrap(), ["status", "--device", "U"]);
        let spec = json!({"version": 1, "app": {"ios": "com.apple.Preferences", "install_path": "a.ipa"}, "actions": []});
        let r = runner_spec(&spec, Path::new("/p/flows/case.json"), "com.apple.Preferences", &steps, true);
        assert_eq!((r["app"]["bundle_id"].as_str(), r["app"]["project_root"].as_str()), (Some("com.apple.Preferences"), Some("/p/flows")));
        assert_eq!((r["name"].as_str(), r["app"].get("install_path"), r["actions"].as_array().map(Vec::len)), (Some("case"), None, Some(1)));
    }

    #[test]
    fn a_step_the_engine_cannot_take_goes_to_the_runner_or_says_why() {
        let gap = |major: u32, a: Value| engine_gap(major, &[json!({"type": "wait"}), a]);
        // iOS 27 takes touch, keys and Device Hub's services itself.
        for a in [
            json!({"type": "pinch"}), json!({"type": "two_finger_tap", "label": "Map"}), json!({"type": "double_tap", "label": "x"}),
            json!({"type": "press_key", "key": "f5"}), json!({"type": "orientation", "value": "landscape_left"}),
            json!({"type": "set_clipboard", "text": "x"}), json!({"type": "set_location", "clear": true}), json!({"type": "set_slider", "percent": 30}),
        ] {
            assert_eq!(gap(27, a.clone()), None, "{a}");
        }
        // iOS 26: no touch from a Mac, so the runner; the step is named.
        let (why, runner) = gap(26, json!({"type": "double_tap", "label": "x"})).unwrap();
        assert!(runner && why.starts_with("step 2: 'double_tap'") && why.contains("iOS 26"));
        assert!(gap(26, json!({"type": "drag", "from": [1, 1], "to": [2, 2]})).unwrap().1);
        assert_eq!(gap(26, json!({"type": "drag", "from": [1, 1], "to": [2, 2], "hold": 0})), None);
        assert!(gap(26, json!({"type": "press_key", "key": "return"})).unwrap().1);
        assert!(!gap(26, json!({"type": "press_key", "key": "f5"})).unwrap().1);
        assert_eq!(gap(26, json!({"type": "press_key", "key": "delete"})), None);
        assert_eq!(gap(26, json!({"type": "set_slider", "percent": 30})), None);
        assert_eq!(gap(26, json!({"type": "set_clipboard", "text": "x"})), None);
        assert_eq!(gap(26, json!({"type": "set_location", "latitude": 1, "longitude": 2})), None);
        assert!(gap(26, json!({"type": "orientation", "value": "landscape_left"})).unwrap().1);
        assert_eq!(gap(26, json!({"type": "dismiss_keyboard", "button": "Done"})), None);
        // Only XCUITest does these, on any iOS.
        assert!(gap(27, json!({"type": "set_permission", "action": "reset", "service": "photos"})).unwrap().1);
        assert!(gap(27, json!({"type": "press_button", "button": "siri", "text": "hi"})).unwrap().1);
        // No engine does these on an iPhone.
        for a in [json!({"type": "shake"}), json!({"type": "push_notification"}), json!({"type": "lock"}), json!({"type": "press_button", "button": "lock"})] {
            assert_eq!(gap(27, a.clone()).map(|g| g.1), Some(false), "{a}");
        }
        // Another platform's step is not looked at.
        assert_eq!(gap(26, json!({"type": "pinch", "on": "android"})), None);
        let d = |os: &str| Device { platform: Platform::Ios, serial: "U".into(), name: "U".into(), state: "device".into(), os: os.into(), sdk: 29, booted: true };
        assert_eq!((ios_major(&d("26.2")), ios_major(&d("27.2.1")), ios_major(&d("?"))), (26, 27, 0));
        assert_eq!(hand_off(&d("27.2"), &[json!({"type": "pinch"})]), Ok(false));
        assert!(hand_off(&d("27.2"), &[json!({"type": "shake"})]).unwrap_err().contains("Simulator only"));
    }

    #[test]
    fn a_helper_s_pattern_matches_only_its_own_phone() {
        let re = regex::Regex::new(&pattern("10.0.0.5:5555")).unwrap();
        assert!(re.is_match("/x/anytap serve --udid 10.0.0.5:5555 --socket /y"));
        assert!(!re.is_match("/x/anytap serve --udid 10.0.0.5:55556 --socket /y"));
        assert!(!re.is_match("sh -c /x/anytap serve --udid 10.0.0.5:5555 --socket "));
    }
}
