//! `anytap carplay`: one mixed phone + CarPlay JSON flow on Simulator or a USB iPhone.
//!
//! Phone steps go to the Simulator and runner engines. The CarPlay surface is separate: Simulator.app is driven by
//! one persistent baguette input process, while Apple's standalone CarPlay Simulator is captured and clicked as a
//! macOS window.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::cli::{home, link};
use crate::phone::Result;
use crate::runner::{self, Device};
use crate::simulator::proc::{self, Output};
use crate::simulator::{self, Lease, Sim, expanded, resolved};

const PRESETS: [(&str, u64, u64, f64); 3] =
    [("widescreen", 1920, 720, 2.0), ("standard", 800, 480, 2.0), ("hd", 1280, 720, 2.0)];
const CAR_TYPES: [&str; 6] =
    ["car_tap", "car_swipe", "car_screenshot", "car_wait_stable", "carplay_connect", "carplay_disconnect"];
const HARDWARE_APPS: [&str; 2] =
    ["/Volumes/Additional Tools/Hardware/CarPlay Simulator.app", "/Applications/CarPlay Simulator.app"];
const BAGUETTE_INSTALL_HINT: &str = "run anytap tools install baguette";
const SIMULATOR_DEFAULTS_DOMAIN: &str = "com.apple.iphonesimulator";
const SIMULATOR_APP: &str = "/Applications/Xcode.app/Contents/Developer/Applications/Simulator.app";
/// As the Python engine wrote it, so that its compiled helper is reused.
const WINDOW_HELPER: &str = concat!("\n", include_str!("../engines/helpers/carplay-window.swift"));

const USAGE: &str = "usage: anytap carplay [-h] {doctor,run} ...";
const HELP: &str = "usage: anytap carplay [-h] {doctor,run} ...

Drive one mixed phone + CarPlay JSON flow on Simulator or a USB iPhone. Phone
actions are delegated to fast_ui / fast_device. The CarPlay surface is
deliberately separate: Simulator.app is driven by one persistent baguette
input process, while Apple's standalone CarPlay Simulator is captured and
clicked as a macOS window.

positional arguments:
  {doctor,run}
    doctor      Read-only CarPlay rig checks
    run         Run one mixed phone + car flow

options:
  -h, --help    show this help message and exit";
const DOCTOR_USAGE: &str = "usage: anytap carplay doctor [-h] --target {sim,hardware} [--udid UDID]
                             [--device DEVICE] [--display DISPLAY]";
const DOCTOR_HELP: &str = "

options:
  -h, --help            show this help message and exit
  --target {sim,hardware}
  --udid UDID
  --device DEVICE
  --display DISPLAY     Expected display: widescreen, standard, hd, or WxH@S";
const RUN_USAGE: &str = "usage: anytap carplay run [-h] --target {sim,hardware} [--udid UDID]
                          [--device DEVICE] [--record] [--display DISPLAY]
                          [--artifacts-root ARTIFACTS_ROOT]
                          flow";
const RUN_HELP: &str = "

positional arguments:
  flow

options:
  -h, --help            show this help message and exit
  --target {sim,hardware}
  --udid UDID
  --device DEVICE
  --record              Record the standalone hardware CarPlay window;
                        unsupported for sim
  --display DISPLAY     One display: widescreen, standard, hd, or WxH@S
  --artifacts-root ARTIFACTS_ROOT";

/// How a run ends early: `Void` when the car was not connected, which is no failure of the app.
enum Stop {
    Void(String),
    Fail(String),
}

impl From<String> for Stop {
    fn from(e: String) -> Self {
        Stop::Fail(e)
    }
}

impl From<&str> for Stop {
    fn from(e: &str) -> Self {
        Stop::Fail(e.into())
    }
}

// MARK: - Programs

/// Python's `subprocess.run`: `check` makes another code than 0 an error.
fn call(args: &[String], check: bool, timeout: f64, input: Option<&str>) -> Result<Output> {
    let options = proc::Options { timeout: Some(timeout), input, ..Default::default() };
    let output = proc::run_with(args, options)
        .map_err(|e| if e.starts_with("[Errno 2]") { format!("command not found: {}", args[0]) } else { e })?;
    if check && output.code != 0 {
        let said = [&output.err, &output.out].into_iter().find(|s| !s.is_empty()).map(|s| s.trim().to_owned());
        let detail = said.unwrap_or_else(|| {
            let quoted: Vec<String> = args.iter().map(|a| proc::quoted(a)).collect();
            format!("Command '[{}]' returned non-zero exit status {}.", quoted.join(", "), output.code)
        });
        return Err(format!("{}: {detail}", args.join(" ")));
    }
    Ok(output)
}

fn run(args: &[&str], check: bool, timeout: f64) -> Result<Output> {
    call(&proc::words(args), check, timeout, None)
}

/// An error as Python writes an OSError.
fn os_error(e: &std::io::Error, path: &Path) -> String {
    let text = e.to_string();
    match e.raw_os_error() {
        Some(n) => {
            let text = text.split(" (os error").next().unwrap_or(&text);
            format!("[Errno {n}] {text}: {}", proc::quoted(&path.to_string_lossy()))
        }
        None => text,
    }
}

/// What Python's `repr` writes for a JSON value.
fn repr(v: &Value) -> String {
    match v {
        Value::String(s) => proc::quoted(s),
        _ => proc::plain(v),
    }
}

// MARK: - Flow and display

fn load_flow(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read flow {}: {}", path.display(), os_error(&e, path)))?;
    let spec: Value = serde_json::from_str(&text).map_err(|e| format!("cannot read flow {}: {e}", path.display()))?;
    if spec["version"].as_f64() != Some(1.0) {
        return Err("flow version must be 1".into());
    }
    if !proc::truthy(&spec["name"]) {
        return Err("flow needs name".into());
    }
    let actions = spec["actions"].as_array().filter(|a| !a.is_empty()).ok_or("flow needs a non-empty actions array")?;
    let mut phone = Vec::new();
    for (index, action) in actions.iter().enumerate().map(|(i, a)| (i + 1, a)) {
        let Some(map) = action.as_object() else { return Err(format!("step {index} must be an object")) };
        match map.get("surface").map_or(Some("phone"), Value::as_str) {
            Some("car") => {
                if !CAR_TYPES.contains(&action["type"].as_str().unwrap_or_default()) {
                    return Err(format!("step {index}: unsupported car action {}", repr(&action["type"])));
                }
                if !proc::truthy(&action["name"]) && !proc::truthy(&action["comment"]) {
                    return Err(format!("step {index}: every car action needs name or comment"));
                }
            }
            Some("phone") => phone.push(without_surface(action)),
            _ => return Err(format!("step {index}: surface must be phone or car")),
        }
    }
    crate::guard::check_actions(&phone)?;
    Ok(spec)
}

fn without_surface(action: &Value) -> Value {
    let mut clean = action.clone();
    if let Some(map) = clean.as_object_mut() {
        map.shift_remove("surface");
    }
    clean
}

fn on_phone(action: &Value) -> bool {
    action.get("surface").is_none_or(|s| s == "phone")
}

#[derive(Clone, Debug, PartialEq)]
struct Display {
    tag: String,
    width: u64,
    height: u64,
    scale: f64,
}

impl Display {
    /// As the armed plist reads.
    fn wanted(&self) -> String {
        format!("{}x{}@{}", self.width, self.height, proc::short(self.scale))
    }
}

/// `scale` as the arm script takes it.
fn scale_text(scale: f64) -> String {
    if scale.fract() == 0.0 { format!("{}", scale as i64) } else { format!("{scale}") }
}

fn parse_display(value: &str) -> Result<Display> {
    let key = value.trim().to_lowercase();
    if let Some((tag, width, height, scale)) = PRESETS.iter().find(|p| p.0 == key) {
        return Ok(Display { tag: (*tag).into(), width: *width, height: *height, scale: *scale });
    }
    let re = regex::Regex::new(r"^(\d+)x(\d+)@([0-9]+(?:\.[0-9]+)?)$").expect("a regex");
    let failed = || "display must be widescreen, standard, hd, or WxH@S (for example 720x480@1)".to_owned();
    let found = re.captures(&key).ok_or_else(failed)?;
    let (width, height, scale) = (found[1].parse::<u64>(), found[2].parse::<u64>(), found[3].parse::<f64>());
    let (Ok(width), Ok(height), Ok(scale)) = (width, height, scale) else { return Err(failed()) };
    if width < 320 || height < 240 || scale <= 0.0 {
        return Err("custom display must be at least 320x240 with scale > 0".into());
    }
    Ok(Display { tag: format!("{width}x{height}@{}", scale_text(scale)), width, height, scale })
}

fn flow_display(spec: &Value, chosen: Option<&str>) -> Result<Display> {
    if let Some(chosen) = chosen.filter(|c| !c.is_empty()) {
        return parse_display(chosen);
    }
    let setup = &spec["setup"];
    let mut configured = setup.get("carplay_display").map_or("widescreen".into(), proc::plain);
    if let (Some(size), None) = (setup.get("carplay_size"), setup.get("carplay_display")) {
        let Some([w, h, s]) = size.as_array().map(Vec::as_slice) else {
            return Err("setup.carplay_size must be [width, height, scale]".into());
        };
        configured = format!("{}x{}@{}", proc::plain(w), proc::plain(h), proc::plain(s));
    }
    parse_display(&configured)
}

// MARK: - Simulator

/// Every available Simulator, with the runtime it belongs to.
fn simctl_devices() -> Result<Vec<(String, Value)>> {
    let listed = run(&["xcrun", "simctl", "list", "devices", "available", "--json"], true, 60.0)?;
    let payload: Value = serde_json::from_str(&listed.out).map_err(|e| e.to_string())?;
    let groups = payload["devices"].as_object().into_iter().flatten();
    let all = groups.flat_map(|(runtime, devices)| {
        devices.as_array().into_iter().flatten().map(move |d| (runtime.clone(), d.clone()))
    });
    Ok(all.collect())
}

fn resolve_simulator(value: Option<&str>) -> Result<Value> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Err("sim target needs --udid or app.simulator".into());
    };
    let mut matches: Vec<Value> = simctl_devices()?.into_iter().map(|(_, d)| d).collect();
    matches.retain(|d| d["udid"] == value || d["name"] == value);
    if matches.len() != 1 {
        return Err(format!("simulator {} matched {} available devices", proc::quoted(value), matches.len()));
    }
    let found = matches.remove(0);
    if !found["name"].as_str().unwrap_or_default().starts_with("agent-tmp-") {
        return Err("CarPlay runs only on disposable simulators named agent-tmp-*".into());
    }
    Ok(found)
}

fn display_plist(udid: &str) -> PathBuf {
    home()
        .join("Library/Developer/CoreSimulator/Devices")
        .join(udid)
        .join("data/Library/Application Support/Simulator/extended_display.plist")
}

/// A plist value as Python's `str` writes it.
fn plist_text(v: Option<&plist::Value>) -> String {
    match v {
        None => "None".into(),
        Some(plist::Value::Integer(n)) => n.to_string(),
        Some(plist::Value::Real(r)) => format!("{r:?}"),
        Some(plist::Value::String(s)) => s.clone(),
        Some(plist::Value::Boolean(b)) => if *b { "True" } else { "False" }.into(),
        Some(other) => format!("{other:?}"),
    }
}

fn plist_truthy(v: Option<&plist::Value>) -> bool {
    match v {
        None => false,
        Some(plist::Value::Boolean(b)) => *b,
        Some(plist::Value::Integer(n)) => n.as_signed() != Some(0),
        Some(plist::Value::Real(r)) => *r != 0.0,
        Some(plist::Value::String(s)) => !s.is_empty(),
        Some(plist::Value::Array(a)) => !a.is_empty(),
        Some(plist::Value::Dictionary(d)) => !d.is_empty(),
        Some(_) => true,
    }
}

fn armed_display(udid: &str) -> (bool, String) {
    armed_at(&display_plist(udid))
}

/// Whether the CarPlay display is armed, and its size; or why not.
fn armed_at(path: &Path) -> (bool, String) {
    let data = plist::Value::from_file(path).ok();
    let Some(data) = data.as_ref().and_then(plist::Value::as_dictionary) else {
        return (false, format!("missing or invalid {}", path.display()));
    };
    if !plist_truthy(data.get("stark")) {
        return (false, "extended display exists but stark=false".into());
    }
    let scale = match data.get("scale") {
        Some(plist::Value::Real(r)) => Some(*r),
        Some(plist::Value::Integer(n)) => n.as_signed().map(|n| n as f64),
        Some(plist::Value::String(s)) => s.trim().parse().ok(),
        Some(plist::Value::Boolean(b)) => Some(f64::from(u8::from(*b))),
        _ => None,
    };
    let Some(scale) = scale else { return (false, "extended display has an invalid scale".into()) };
    (true, format!("{}x{}@{}", plist_text(data.get("width")), plist_text(data.get("height")), proc::short(scale)))
}

fn simulator_defaults() -> Result<plist::Dictionary> {
    let result = run(&["defaults", "export", SIMULATOR_DEFAULTS_DOMAIN, "-"], false, 60.0)?;
    if result.code != 0 || result.out.trim().is_empty() {
        return Ok(plist::Dictionary::new());
    }
    let value = plist::Value::from_reader(std::io::Cursor::new(result.out.into_bytes()))
        .map_err(|e| format!("cannot read Simulator.app defaults: {e}"))?;
    Ok(value.into_dictionary().unwrap_or_default())
}

fn simulator_app_running() -> bool {
    run(&["pgrep", "-x", "Simulator"], false, 60.0).is_ok_and(|o| o.code == 0)
}

/// What arming CarPlay changes, to put back when a run fails.
#[derive(Debug, PartialEq)]
struct ArmState {
    extended_display: Option<Vec<u8>>,
    /// Each key, with its value when it was set.
    defaults: Vec<(String, Option<plist::Value>)>,
    simulator_app_running: bool,
}

fn snapshot_carplay_arm_state(udid: &str) -> Result<ArmState> {
    snapshot_at(&display_plist(udid), udid)
}

fn snapshot_at(path: &Path, udid: &str) -> Result<ArmState> {
    let domain = simulator_defaults()?;
    let keys = [
        "CarPlayConfig".into(),
        "CarPlayExtraOptions".into(),
        format!("DevicePreferences.{udid}.SimulatorExternalDisplay"),
    ];
    Ok(ArmState {
        extended_display: path.exists().then(|| std::fs::read(path)).transpose().map_err(|e| os_error(&e, path))?,
        defaults: keys.into_iter().map(|k| (k.clone(), domain.get(&k).cloned())).collect(),
        simulator_app_running: simulator_app_running(),
    })
}

/// Simulator.app's defaults with the keys of `snapshot` as they were.
fn restored_defaults(mut domain: plist::Dictionary, snapshot: &ArmState) -> plist::Dictionary {
    for (key, value) in &snapshot.defaults {
        match value {
            Some(value) => {
                domain.insert(key.clone(), value.clone());
            }
            None => {
                domain.remove(key);
            }
        }
    }
    domain
}

fn restore_carplay_arm_state(snapshot: &ArmState, udid: &str, was_booted: bool) -> Result<()> {
    restore_at(snapshot, &display_plist(udid), udid, was_booted)
}

fn restore_at(snapshot: &ArmState, path: &Path, udid: &str, was_booted: bool) -> Result<()> {
    // CoreSimulator can overwrite this plist while either process is live, so stop both first.
    quit_simulator_app_for_rearm()?;
    run(&["xcrun", "simctl", "shutdown", udid], false, 30.0)?;
    match &snapshot.extended_display {
        None => {
            let _ = std::fs::remove_file(path);
        }
        Some(bytes) => {
            let parent = path.parent().unwrap_or(Path::new("/"));
            std::fs::create_dir_all(parent)
                .and_then(|()| std::fs::write(path, bytes))
                .map_err(|e| os_error(&e, path))?;
        }
    }
    let domain = restored_defaults(simulator_defaults()?, snapshot);
    let mut payload = Vec::new();
    plist::Value::Dictionary(domain).to_writer_xml(&mut payload).map_err(|e| e.to_string())?;
    let payload = String::from_utf8_lossy(&payload).into_owned();
    call(&proc::words(&["defaults", "import", SIMULATOR_DEFAULTS_DOMAIN, "-"]), true, 60.0, Some(&payload))?;
    if was_booted {
        run(&["xcrun", "simctl", "boot", udid], false, 30.0)?;
        run(&["xcrun", "simctl", "bootstatus", udid, "-b"], true, 120.0)?;
    }
    if snapshot.simulator_app_running {
        run(&["open", "-a", SIMULATOR_APP, "--args", "-CurrentDeviceUDID", udid], true, 30.0)?;
    }
    Ok(())
}

// MARK: - baguette

fn runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return runnable(Path::new(name)).then(|| name.into());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| runnable(p))
}

fn baguette_path() -> String {
    let candidate = simulator::baguette_executable();
    let path = expanded(&candidate);
    if runnable(&path) {
        return std::fs::canonicalize(&path).unwrap_or(path).to_string_lossy().into_owned();
    }
    which(&candidate).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

fn baguette_version(binary: &str) -> String {
    if binary.is_empty() {
        return String::new();
    }
    match run(&[binary, "--version"], false, 60.0) {
        Ok(o) if o.code == 0 => {
            let said = if o.out.is_empty() { &o.err } else { &o.out };
            said.trim().lines().next().unwrap_or_default().to_owned()
        }
        _ => "unknown".into(),
    }
}

unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

fn terminate(child: &Child) {
    // SAFETY: a signal to a child this process started and has not reaped.
    unsafe { kill(child.id() as i32, 15) };
}

/// Waits up to `seconds` for it to end: whether it did.
fn ended(child: &mut Child, seconds: f64) -> bool {
    let end = Instant::now() + proc::span(seconds);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) if Instant::now() >= end => return false,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// One input process for the whole flow; warm it because its first event is often lost.
struct BaguetteInput {
    udid: String,
    width: u64,
    height: u64,
    binary: String,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    /// Lines from its stdout (`true`) and stderr; `None` at the end of one.
    lines: Option<Receiver<(bool, Option<String>)>>,
}

impl BaguetteInput {
    fn new(udid: &str, width: u64, height: u64) -> Self {
        let binary = baguette_path();
        BaguetteInput { udid: udid.into(), width, height, binary, child: None, stdin: None, lines: None }
    }

    fn start(&mut self) -> Result<()> {
        let args = ["input", "--udid", &self.udid, "--display", "carplay", "--require-existing-display"];
        let mut child = Command::new(&self.binary)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| os_error(&e, Path::new(&self.binary)))?;
        let (send, lines) = channel();
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let mut readers: Vec<(bool, Box<dyn std::io::Read + Send>)> = Vec::new();
        if let Some(out) = out {
            readers.push((true, Box::new(out)));
        }
        if let Some(err) = err {
            readers.push((false, Box::new(err)));
        }
        for (first, pipe) in readers {
            let send = send.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines() {
                    let Ok(line) = line else { break };
                    if send.send((first, Some(line))).is_err() {
                        return;
                    }
                }
                let _ = send.send((first, None));
            });
        }
        self.stdin = child.stdin.take();
        self.child = Some(child);
        self.lines = Some(lines);
        Ok(())
    }

    fn open(&mut self) -> Result<()> {
        self.start()?;
        self.send(&json!({"type": "tap", "x": 1, "y": 1, "width": self.width, "height": self.height}), true)
    }

    fn write(&mut self, event: &Value) -> Result<()> {
        let stopped = || "baguette input session stopped".to_owned();
        let running = self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        let (Some(stdin), Some(lines), true) = (self.stdin.as_mut(), self.lines.as_ref(), running) else {
            return Err(stopped());
        };
        stdin.write_all(format!("{event}\n").as_bytes()).and_then(|()| stdin.flush()).map_err(|_| stopped())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut diagnostics = Vec::new();
        let mut acknowledgement = String::new();
        loop {
            match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok((true, line)) => {
                    acknowledgement = line.unwrap_or_default().trim().to_owned();
                    break;
                }
                Ok((false, Some(line))) => {
                    let line = line.trim();
                    if !line.is_empty() {
                        diagnostics.push(line.to_owned());
                    }
                }
                Ok((false, None)) => {}
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        if acknowledgement.is_empty() {
            let detail = if diagnostics.is_empty() { String::new() } else { format!(": {}", diagnostics.join("; ")) };
            return Err(format!("baguette input produced no acknowledgement{detail}"));
        }
        let payload: Value = serde_json::from_str(&acknowledgement).unwrap_or(json!({}));
        if payload["ok"] == false || proc::truthy(&payload["error"]) {
            let said = if proc::truthy(&payload["error"]) { proc::plain(&payload["error"]) } else { acknowledgement };
            return Err(format!("baguette input: {said}"));
        }
        Ok(())
    }

    fn send(&mut self, event: &Value, retry: bool) -> Result<()> {
        match self.write(event) {
            Err(e) if !retry => Err(e),
            Err(_) => {
                run(&[&self.binary, "heal", "--udid", &self.udid], false, 30.0)?;
                reattach_sim_carplay_window()?;
                self.stop();
                self.start()?;
                self.write(event)
            }
            ok => ok,
        }
    }

    fn stop(&mut self) {
        drop(self.stdin.take());
        self.lines = None;
        if let Some(mut child) = self.child.take()
            && !ended(&mut child, 3.0)
        {
            terminate(&child);
            if !ended(&mut child, 3.0) {
                let _ = child.kill();
                ended(&mut child, 3.0);
            }
        }
    }
}

impl Drop for BaguetteInput {
    fn drop(&mut self) {
        self.stop();
    }
}

fn coordinate(value: &Value, extent: u64, label: &str) -> Result<u64> {
    let mut number = match value {
        Value::Null | Value::Array(_) | Value::Object(_) => None,
        v => proc::float(v).ok(),
    }
    .ok_or(format!("{label} must be a number"))?;
    let extent = extent as f64;
    if (0.0..=1.0).contains(&number) {
        number *= extent;
    }
    if number < 0.0 || number > extent {
        return Err(format!("{label}={} is outside 0..{extent}", proc::short(number)));
    }
    Ok(number.round_ties_even() as u64)
}

fn png_size(path: &Path) -> Result<(u64, u64)> {
    let bytes = std::fs::read(path).map_err(|e| os_error(&e, path))?;
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || &bytes[12..16] != b"IHDR" {
        return Err(format!("baguette returned an invalid PNG: {}", path.display()));
    }
    let number = |at: usize| u64::from(u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes")));
    Ok((number(16), number(20)))
}

fn baguette_screenshot(udid: &str, output: &Path, expected: Option<(u64, u64)>) -> Result<()> {
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|e| os_error(&e, parent))?;
    }
    let binary = baguette_path();
    if binary.is_empty() {
        return Err(format!("baguette is missing; {BAGUETTE_INSTALL_HINT}"));
    }
    shoot(&binary, udid, output, expected)
}

fn shoot(binary: &str, udid: &str, output: &Path, expected: Option<(u64, u64)>) -> Result<()> {
    let out = output.to_string_lossy();
    let command = [binary, "screenshot", "--udid", udid, "--display", "carplay", "-o", &out];
    let mut result = run(&command, false, 30.0)?;
    if result.code != 0 && format!("{}{}", result.err, result.out).contains("no CarPlay framebuffer is attached") {
        run(&[binary, "heal", "--udid", udid], false, 30.0)?;
        reattach_sim_carplay_window()?;
        result = run(&command, false, 30.0)?;
    }
    if result.code != 0 {
        let detail = if result.err.is_empty() { &result.out } else { &result.err };
        return Err(format!("{}: {}", command.join(" "), detail.trim()));
    }
    if std::fs::metadata(output).map_or(true, |m| m.len() == 0) {
        return Err("baguette returned no CarPlay screenshot".into());
    }
    if let Some((width, height)) = expected {
        let (w, h) = png_size(output)?;
        if (w, h) != (width, height) {
            return Err(format!(
                "CarPlay framebuffer is {w}x{h}, requested {width}x{height}; close and re-arm the CarPlay display"
            ));
        }
    }
    Ok(())
}

/// Captures until two pictures in a row are the same.
fn stable_screenshot(
    capture: &mut dyn FnMut(&Path) -> Result<()>,
    folder: &Path,
    stem: &str,
    timeout: f64,
) -> Result<PathBuf> {
    let mut previous: Option<Vec<u8>> = None;
    let deadline = Instant::now() + proc::span(timeout);
    let mut count = 0;
    loop {
        let path = folder.join(format!(".{stem}-{count}.png"));
        capture(&path)?;
        let current = std::fs::read(&path).map_err(|e| os_error(&e, &path))?;
        let _ = std::fs::remove_file(&path);
        if previous.as_ref() == Some(&current) {
            let last = folder.join(format!("{stem}.png"));
            std::fs::write(&last, current).map_err(|e| os_error(&e, &last))?;
            return Ok(last);
        }
        if Instant::now() >= deadline {
            return Err(format!("CarPlay screen did not stabilize in {}s", proc::short(timeout)));
        }
        previous = Some(current);
        count += 1;
        proc::sleep(0.5)?;
    }
}

// MARK: - CarPlay Simulator, Apple's standalone app

fn window_helper() -> Result<PathBuf> {
    let cache = home().join("Library/Caches/anytap/helpers/carplay");
    std::fs::create_dir_all(&cache).map_err(|e| os_error(&e, &cache))?;
    let (source, binary) = (cache.join("window.swift"), cache.join("window-helper"));
    let current = std::fs::read_to_string(&source).unwrap_or_default();
    if !binary.exists() || current != WINDOW_HELPER {
        std::fs::write(&source, WINDOW_HELPER).map_err(|e| os_error(&e, &source))?;
        let (source, out) = (source.to_string_lossy(), binary.to_string_lossy());
        let args = ["xcrun", "swiftc", "-framework", "Cocoa", "-framework", "CoreGraphics", &source, "-o", &out];
        run(&args, true, 120.0)?;
    }
    Ok(binary)
}

fn hardware_window() -> Result<Value> {
    let result = run(&[&window_helper()?.to_string_lossy(), "window"], false, 60.0)?;
    if result.code != 0 || result.out.trim().is_empty() {
        return Err("CarPlay Simulator window not found; open a session first".into());
    }
    serde_json::from_str(&result.out).map_err(|e| e.to_string())
}

fn hardware_capture(output: &Path) -> Result<()> {
    let info = hardware_window()?;
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|e| os_error(&e, parent))?;
    }
    run(&["screencapture", "-x", "-l", &proc::plain(&info["id"]), &output.to_string_lossy()], true, 30.0)?;
    if std::fs::metadata(output).map_or(true, |m| m.len() == 0) {
        return Err("CarPlay Simulator window capture failed".into());
    }
    Ok(())
}

fn hardware_tap(x: f64, y: f64, normalized: bool) -> Result<()> {
    let info = hardware_window()?;
    let number = |k: &str| proc::float(&info[k]);
    let (width, height) = (number("width")?, number("height")?);
    let px = if normalized || (0.0..=1.0).contains(&x) { x * width } else { x };
    let py = if normalized || (0.0..=1.0).contains(&y) { y * height } else { y };
    if !((0.0..=width).contains(&px) && (0.0..=height).contains(&py)) {
        return Err("car tap is outside the CarPlay Simulator window".into());
    }
    let (at_x, at_y) = (format!("{:?}", number("x")? + px), format!("{:?}", number("y")? + py));
    run(&[&window_helper()?.to_string_lossy(), "tap", &at_x, &at_y], true, 60.0).map(|_| ())
}

fn carplay_ui_text() -> String {
    let script = r#"tell application "System Events" to tell process "CarPlay Simulator"
if not (exists window 1) then return ""
set frontmost to true
set xs to entire contents of window 1
set out to ""
repeat with x in xs
try
set out to out & " " & (name of x as text) & " " & (description of x as text) & " " & (value of x as text)
end try
end repeat
return out
end tell"#;
    run(&["osascript", "-e", script], false, 30.0)
        .map_or_else(|e| e, |o| format!("{} {}", o.out, o.err).trim().to_owned())
}

/// The car shows the automaker's screen, not CarPlay.
fn disconnected_text(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("automaker ui")
        || (text.contains("disconnected") && !text.replace("disconnected", "").contains("connected"))
}

fn toggle_connection(want_connected: bool) -> Result<()> {
    let wanted = if want_connected { "Disconnected" } else { "Connected" };
    let script = format!(
        r#"tell application "System Events" to tell process "CarPlay Simulator"
set frontmost to true
set xs to entire contents of window 1
repeat with x in xs
try
set blob to (name of x as text) & " " & (description of x as text) & " " & (value of x as text)
if blob contains "{wanted}" then click x
end try
end repeat
end tell"#
    );
    let result = run(&["osascript", "-e", &script], false, 30.0)?;
    if result.code != 0 {
        return Err(format!("could not click the {wanted} CarPlay toggle: {}", result.err.trim()));
    }
    proc::sleep(2.0)
}

fn hardware_app() -> Option<PathBuf> {
    HARDWARE_APPS.iter().map(PathBuf::from).find(|p| p.exists())
}

fn connected_iphones() -> Vec<Device> {
    let mut devices = runner::physical_devices().unwrap_or_default();
    devices.retain(|d| d.connected);
    devices
}

/// An iPhone as Python's `json.dumps` wrote its record, for `--device` to match a part of.
fn device_text(d: &Device) -> String {
    let transport = if d.transport.is_empty() { Value::Null } else { json!(d.transport) };
    let record = json!({
        "udid": d.udid, "name": d.name, "os": d.os, "connected": d.connected, "transport": transport, "details": d.details,
    });
    proc::ascii(&proc::dumps(&record))
}

// MARK: - Doctor

fn check_line(failed: &mut bool, level: &str, name: &str, detail: &str, fix: &str) {
    let suffix = if !fix.is_empty() && level != "OK" { format!("; fix: {fix}") } else { String::new() };
    println!("{level} {name}: {detail}{suffix}");
    *failed |= level == "FAIL";
}

fn doctor(target: &str, udid: Option<&str>, device: Option<&str>, display: &str) -> Result<i32> {
    let mut failed = false;
    let mut check =
        |level: &str, name: &str, detail: &str, fix: &str| check_line(&mut failed, level, name, detail, fix);
    let ok = |good: bool, bad: &'static str| if good { "OK" } else { bad };
    if target == "sim" {
        let found = Path::new(SIMULATOR_APP).exists();
        let detail = if found { SIMULATOR_APP } else { "not found" };
        check(
            ok(found, "FAIL"),
            "xcode-26.6-simulator",
            detail,
            "install/select Xcode 26.6 at /Applications/Xcode.app",
        );
        let version = run(&["/usr/bin/xcodebuild", "-version"], false, 60.0)?;
        let actual = version.out.lines().next().unwrap_or("unknown").to_owned();
        let level = ok(regex::Regex::new(r"Xcode 26\.6(?:\D|$)").expect("a regex").is_match(&actual), "WARN");
        check(
            level,
            "xcode-version",
            &actual,
            "CarPlay needs Xcode 26.6 Simulator.app; the build toolchain may remain Xcode 27",
        );
        let devices = simctl_devices()?;
        let ios265 = devices.iter().any(|(runtime, _)| runtime.contains("iOS-26-5"));
        let detail = if ios265 { "iOS 26.5 available" } else { "iOS 26.5 missing" };
        check(ok(ios265, "FAIL"), "runtime", detail, "install the iOS 26.5 Simulator runtime");
        if let Some(udid) = udid.filter(|u| !u.is_empty()) {
            let chosen = resolve_simulator(Some(udid)).and_then(|chosen| {
                let named = format!("{} ({})", proc::plain(&chosen["name"]), proc::plain(&chosen["udid"]));
                check("OK", "simulator-name", &named, "");
                let expected = parse_display(display)?;
                let (armed, detail) = armed_display(&proc::plain(&chosen["udid"]));
                let wanted = expected.wanted();
                let fix = format!("arm preset {} ({wanted}) with setup.carplay_arm_script", expected.tag);
                check(ok(armed && detail == wanted, "FAIL"), "display-armed", &detail, &fix);
                Ok(())
            });
            if let Err(e) = chosen {
                check("FAIL", "simulator-name", &e, "create an agent-tmp-* simulator");
            }
        } else {
            let count = devices
                .iter()
                .filter(|(_, d)| d["name"].as_str().unwrap_or_default().starts_with("agent-tmp-"))
                .count();
            let detail =
                if count > 0 { format!("{count} agent-tmp-* simulator(s)") } else { "no target selected".into() };
            check(
                ok(count > 0, "WARN"),
                "simulator-name",
                &detail,
                "pass --udid after creating an agent-tmp-* simulator",
            );
        }
        let binary = baguette_path();
        let version = baguette_version(&binary);
        let version = if version.is_empty() { "unknown".into() } else { version };
        let detail = if binary.is_empty() { "missing".into() } else { format!("{version} ({binary})") };
        check(
            ok(!binary.is_empty(), "FAIL"),
            "baguette",
            &detail,
            &format!("{BAGUETTE_INSTALL_HINT}; doctor never installs tools"),
        );
    } else {
        let app = hardware_app();
        let detail = app.as_ref().map_or("not found".into(), |a| a.display().to_string());
        check(
            ok(app.is_some(), "FAIL"),
            "carplay-simulator-app",
            &detail,
            "mount Additional Tools or copy CarPlay Simulator.app to /Applications",
        );
        let mut phones = connected_iphones();
        phones.retain(|p| device.is_none_or(|d| d.is_empty() || device_text(p).contains(d)));
        let detail = if phones.is_empty() {
            "no matching connected iPhone".into()
        } else {
            format!("{} matching connected iPhone(s)", phones.len())
        };
        check(ok(!phones.is_empty(), "FAIL"), "iphone-usb", &detail, "unlock the iPhone and connect it over USB");
        match hardware_window() {
            Ok(info) => {
                let [name, width, height] = ["name", "width", "height"].map(|k| proc::plain(&info[k]));
                check("OK", "carplay-window", &format!("{name} {width}x{height}"), "");
                let text = carplay_ui_text().to_lowercase();
                let disconnected = text.contains("automaker ui") || text.contains("disconnected");
                let detail = if disconnected { "Automaker UI / disconnected" } else { "connected" };
                let fix = "click Disconnected or relaunch CarPlay Simulator if Connecting is stuck";
                check(if disconnected { "FAIL" } else { "OK" }, "connection", detail, fix);
            }
            Err(e) => check("WARN", "carplay-window", &e, "open a CarPlay Simulator session"),
        }
        // Cheap relaunch heuristic: compare the app process start against the newest .app mtime known to devicectl.
        let ps = run(&["ps", "-axo", "lstart=,comm="], false, 60.0)?.out;
        let line = ps.lines().find(|l| l.trim_end().ends_with("CarPlay Simulator"));
        let detail = line.map_or("CarPlay Simulator is not running".into(), |l| {
            format!("{}; app install time unavailable", l.trim())
        });
        check(
            "WARN",
            "relaunch-after-install",
            &detail,
            "after every device install, quit the whole app and reopen it",
        );
        let fix = "use a DEV/STG build and record its build marker; DEV may need a granted carplay-video profile";
        check("WARN", "build", "cannot prove DEV/STG from the simulator window", fix);
    }
    println!("DOCTOR {} target={target}", if failed { "FAIL" } else { "OK" });
    Ok(i32::from(failed))
}

// MARK: - Arming Simulator.app

/// Clears Simulator.app's cached CarPlayConfig without touching simulator device state.
fn quit_simulator_app_for_rearm() -> Result<()> {
    let script = r#"tell application "System Events"
if not (exists process "Simulator") then return "not-running"
tell process "Simulator"
repeat with w in windows
set windowName to name of w as text
if windowName does not contain "agent-tmp-" and windowName is not "TV Out Extended Setup" then return "unsafe:" & windowName
end repeat
click menu item "Quit Simulator" of menu "Simulator" of menu bar 1
end tell
return "quit"
end tell"#;
    let result = run(&["osascript", "-e", script], false, 20.0)?;
    let answer = result.out.trim();
    if result.code != 0 || answer.starts_with("unsafe:") {
        let mut detail = answer.strip_prefix("unsafe:").unwrap_or(answer).to_owned();
        if detail.is_empty() {
            detail = if result.err.is_empty() { "System Events failed" } else { &result.err }.trim().to_owned();
        }
        return Err(format!("cannot re-arm while a non-agent Simulator window is open ({detail}); close it and retry"));
    }
    if answer != "quit" {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if run(&["pgrep", "-x", "Simulator"], false, 60.0)?.code != 0 {
            return Ok(());
        }
        proc::sleep(0.25)?;
    }
    Err("Simulator.app did not quit before CarPlay re-arm".into())
}

fn not_armed(armed: bool, current: &str) -> &str {
    if armed { current } else { "not armed" }
}

fn preflight_simulator(spec: &Value, udid: &str, display: &Display, record: bool) -> Result<String> {
    if record {
        return Err(
            "--record is not supported for --target sim; use car_screenshot steps or run hardware recording".into()
        );
    }
    if !Path::new(SIMULATOR_APP).is_dir() {
        return Err("Xcode 26.6 Simulator.app is missing; run doctor --target sim".into());
    }
    let binary = baguette_path();
    if binary.is_empty() {
        return Err(format!("baguette is missing; {BAGUETTE_INSTALL_HINT}"));
    }
    baguette_version(&binary);
    let wanted = display.wanted();
    let (armed, current) = armed_display(udid);
    if !armed || current != wanted {
        let script = spec["setup"].get("carplay_arm_script").filter(|s| proc::truthy(s));
        if !script.is_some_and(|s| resolved(&expanded(&proc::plain(s))).is_file()) {
            return Err(format!(
                "CarPlay display is {}; requested {wanted}; set setup.carplay_arm_script to an existing file",
                not_armed(armed, &current)
            ));
        }
    }
    Ok(binary)
}

fn preflight_hardware(app: &Value, device: Option<&str>) -> Result<Device> {
    if hardware_app().is_none() {
        return Err("Apple CarPlay Simulator.app not found; run doctor --target hardware".into());
    }
    let named =
        device.filter(|d| !d.is_empty()).map(str::to_owned).or_else(|| app["device"].as_str().map(str::to_owned));
    let device = runner::resolve_device(named.as_deref())?;
    if !device.connected {
        return Err(format!("{} is not connected", device.name));
    }
    Ok(device)
}

fn arm_simulator(spec: &Value, udid: &str, display: &Display) -> Result<()> {
    arm_with(spec, armed_display(udid), udid, display)
}

fn arm_with(spec: &Value, (armed, current): (bool, String), udid: &str, display: &Display) -> Result<()> {
    let wanted = display.wanted();
    if armed && current == wanted {
        return Ok(());
    }
    let Some(script) = spec["setup"].get("carplay_arm_script").filter(|s| proc::truthy(s)) else {
        return Err(format!(
            "CarPlay display is {}; requested {wanted}; set setup.carplay_arm_script",
            not_armed(armed, &current)
        ));
    };
    let script = resolved(&expanded(&proc::plain(script)));
    if !script.is_file() {
        return Err(format!("carplay_arm_script not found: {}", script.display()));
    }
    quit_simulator_app_for_rearm()?;
    let (width, height) = (display.width.to_string(), display.height.to_string());
    run(&[&script.to_string_lossy(), udid, &width, &height, &scale_text(display.scale)], true, 180.0).map(|_| ())
}

fn require_armed_display(udid: &str, display: &Display) -> Result<()> {
    armed_within(&mut || armed_display(udid), display, 10.0)
}

fn armed_within(read: &mut dyn FnMut() -> (bool, String), display: &Display, wait: f64) -> Result<()> {
    let wanted = display.wanted();
    let deadline = Instant::now() + proc::span(wait);
    let (mut armed, mut current) = read();
    while (!armed || current != wanted) && Instant::now() < deadline {
        proc::sleep(0.5)?;
        (armed, current) = read();
    }
    if !armed || current != wanted {
        return Err(format!("CarPlay display opened as {}, requested {wanted}", not_armed(armed, &current)));
    }
    Ok(())
}

/// SimulatorExternalDisplay normally opens it; the menu is used only when the window is absent.
const OPEN_CARPLAY: &str = r#"tell application "System Events" to tell process "Simulator"
set frontmost to true
set hasCarPlay to false
repeat with w in windows
if (name of w as text) contains "CarPlay" then set hasCarPlay to true
end repeat
if not hasCarPlay then
click menu "I/O" of menu bar 1
delay 0.5
click menu item "External Displays" of menu "I/O" of menu bar 1
delay 0.5
click menu item "CarPlay…" of menu 1 of menu item "External Displays" of menu "I/O" of menu bar 1
delay 3
if exists window "TV Out Extended Setup" then click button "Run" of window "TV Out Extended Setup"
delay 7
end if
return hasCarPlay
end tell"#;

fn ensure_sim_carplay_window() -> Result<()> {
    if run(&["osascript", "-e", OPEN_CARPLAY], false, 20.0)?.code != 0 {
        return Err("could not open Simulator.app's CarPlay window through System Events; \
allow Accessibility or open I/O > External Displays > CarPlay"
            .into());
    }
    Ok(())
}

fn sim_carplay_window_exists(simulator_name: &str) -> bool {
    let script = r#"on run argv
set simulatorName to item 1 of argv
tell application "System Events"
if not (exists process "Simulator") then return "false"
tell process "Simulator"
repeat with w in windows
set windowName to name of w as text
if windowName contains simulatorName and windowName contains "CarPlay" then return "true"
end repeat
end tell
end tell
return "false"
end run"#;
    run(&["osascript", "-e", script, simulator_name], false, 20.0).is_ok_and(|o| o.code == 0 && o.out.trim() == "true")
}

fn close_sim_carplay_window(simulator_name: &str) {
    let script = r#"on run argv
set simulatorName to item 1 of argv
tell application "System Events"
if not (exists process "Simulator") then return
tell process "Simulator"
repeat with w in windows
set windowName to name of w as text
if windowName contains simulatorName and windowName contains "CarPlay" then perform action "AXClose" of w
end repeat
end tell
end tell
end run"#;
    let _ = run(&["osascript", "-e", script, simulator_name], false, 20.0);
}

/// Boots without re-arming, then selects the device in Xcode 26.6 Simulator.app.
fn ensure_simulator_ready(udid: &str) -> Result<()> {
    Sim::new(udid).ensure_booted()?;
    run(&["open", "-a", SIMULATOR_APP, "--args", "-CurrentDeviceUDID", udid], true, 30.0)?;
    proc::sleep(2.0)
}

/// Recovery for a visible but detached or black framebuffer: one Disabled -> CarPlay cycle.
fn reattach_sim_carplay_window() -> Result<()> {
    let script = r#"tell application "System Events" to tell process "Simulator"
set frontmost to true
click menu item "Disabled" of menu 1 of menu item "External Displays" of menu "I/O" of menu bar 1
delay 2
click menu item "CarPlay…" of menu 1 of menu item "External Displays" of menu "I/O" of menu bar 1
delay 3
if exists window "TV Out Extended Setup" then click button "Run" of window "TV Out Extended Setup"
delay 7
end tell"#;
    if run(&["osascript", "-e", script], false, 20.0)?.code != 0 {
        return Err("could not reattach Simulator.app's CarPlay framebuffer through System Events".into());
    }
    Ok(())
}

fn relaunch_hardware_app() -> Result<()> {
    let app = hardware_app().ok_or("Apple CarPlay Simulator.app not found")?;
    run(&["osascript", "-e", r#"tell application "CarPlay Simulator" to quit"#], false, 20.0)?;
    proc::sleep(2.0)?;
    run(&["open", "-a", &app.to_string_lossy()], true, 30.0)?;
    proc::sleep(5.0)
}

fn wait_for_hardware_window(timeout: f64) -> Result<Value> {
    let deadline = Instant::now() + proc::span(timeout);
    loop {
        let error = match hardware_window() {
            Ok(info) => return Ok(info),
            Err(e) => e,
        };
        if Instant::now() >= deadline {
            return Err(error);
        }
        proc::sleep(0.5)?;
    }
}

// MARK: - Phone steps

/// The flow without its steps, for a Simulator session on `simulator`.
fn phone_flow_file(spec: &Value, simulator: &str, folder: &Path) -> Result<PathBuf> {
    let mut phone = Map::new();
    for (key, value) in spec.as_object().into_iter().flatten() {
        if key != "actions" && key != "case" {
            phone.insert(key.clone(), value.clone());
        }
    }
    phone.insert("actions".into(), json!([]));
    let app = phone.entry("app").or_insert_with(|| json!({}));
    if let Some(app) = app.as_object_mut() {
        app.insert("simulator".into(), json!(simulator));
    }
    let path = folder.join("phone-session.json");
    let text = serde_json::to_string_pretty(&Value::Object(phone)).map_err(|e| e.to_string())? + "\n";
    std::fs::write(&path, text).map_err(|e| os_error(&e, &path))?;
    Ok(path)
}

type Pointers = Vec<(PathBuf, Option<Vec<u8>>)>;

fn snapshot_session_pointers(udid: &str) -> Pointers {
    snapshot_files(&[simulator::session_pointer(None), simulator::session_pointer(Some(udid))])
}

fn snapshot_files(paths: &[PathBuf]) -> Pointers {
    paths.iter().map(|p| (p.clone(), std::fs::read(p).ok())).collect()
}

fn restore_files(snapshot: &Pointers) {
    for (path, contents) in snapshot {
        let _ = match contents {
            None => std::fs::remove_file(path),
            Some(bytes) => std::fs::write(path, bytes),
        };
    }
}

/// The Simulator session of a flow's phone steps.
struct PhoneSim {
    sim: Sim,
    session: Value,
}

impl PhoneSim {
    fn bundle(&self) -> String {
        proc::plain(&self.session["bundle_id"])
    }

    fn execute(&mut self, action: &Value, artifacts: &Path, index: usize, prompts: &[Value]) -> Result<()> {
        let bundle = self.bundle();
        self.sim.execute(&without_surface(action), artifacts, index, prompts, false, &bundle).map(|_| ())
    }
}

fn run_phone_hardware(action: &Value, device: &Device, artifacts: &Path) -> Result<()> {
    let clean = without_surface(action);
    let number = |k: &str, default: f64| clean.get(k).map_or(Ok(default), proc::float);
    let timeout = 30.0 + number("timeout", 6.0)? + number("seconds", 0.0)?;
    let payload = json!({"op": "action", "action": clean, "wait_for_idle": false});
    let mut response = runner::request(&device.udid, &payload, timeout)?;
    runner::save_screenshots(&mut response, artifacts)?;
    if response["status"] != "pass" {
        return Err(response.get("error").map_or("phone action failed".into(), proc::plain));
    }
    Ok(())
}

fn require_phone_response(response: &Value, fallback: &str) -> Result<()> {
    if response["status"] != "pass" {
        let error = &response["error"];
        return Err(if proc::truthy(error) { proc::plain(error) } else { fallback.into() });
    }
    Ok(())
}

// MARK: - Car steps

/// What a car_tap or car_swipe sends to baguette.
fn car_event(action: &Value, width: u64, height: u64) -> Result<Value> {
    if action["type"] == "car_tap" {
        let (x, y) = (coordinate(&action["x"], width, "x")?, coordinate(&action["y"], height, "y")?);
        return Ok(json!({"type": "tap", "x": x, "y": y, "width": width, "height": height}));
    }
    Ok(json!({
        "type": "swipe", "startX": coordinate(&action["x1"], width, "x1")?, "startY": coordinate(&action["y1"], height, "y1")?,
        "endX": coordinate(&action["x2"], width, "x2")?, "endY": coordinate(&action["y2"], height, "y2")?,
        "width": width, "height": height, "duration": action.get("duration").map_or(Ok(0.35), proc::float)?,
    }))
}

/// Where a car_screenshot goes.
fn shot_path(action: &Value, artifacts: &Path, index: usize, default: &str) -> PathBuf {
    let file = &action["file"];
    if proc::truthy(file) {
        return artifacts.join(proc::plain(file));
    }
    artifacts.join(format!("{index:02}-{}.png", action.get("name").map_or(default.into(), proc::plain)))
}

fn stem(action: &Value, index: usize) -> String {
    format!("{index:02}-{}", action.get("name").map_or("stable".into(), proc::plain))
}

fn wait_timeout(action: &Value) -> Result<f64> {
    action.get("timeout").map_or(Ok(8.0), proc::float)
}

fn car_action_sim(
    action: &Value,
    input: &mut BaguetteInput,
    udid: &str,
    size: (u64, u64),
    artifacts: &Path,
    index: usize,
) -> Result<Option<PathBuf>> {
    let (width, height) = size;
    match action["type"].as_str().unwrap_or_default() {
        "car_tap" | "car_swipe" => input.send(&car_event(action, width, height)?, true)?,
        "car_screenshot" => {
            let output = shot_path(action, artifacts, index, "car");
            baguette_screenshot(udid, &output, Some(size))?;
            return Ok(Some(output));
        }
        "car_wait_stable" => {
            let mut capture = |path: &Path| baguette_screenshot(udid, path, Some(size));
            return stable_screenshot(&mut capture, artifacts, &stem(action, index), wait_timeout(action)?).map(Some);
        }
        kind => return Err(format!("{kind} is hardware-only")),
    }
    Ok(None)
}

fn car_action_hardware(action: &Value, artifacts: &Path, index: usize) -> std::result::Result<Option<PathBuf>, Stop> {
    match action["type"].as_str().unwrap_or_default() {
        "carplay_connect" => toggle_connection(true)?,
        "carplay_disconnect" => {
            toggle_connection(false)?;
            return Ok(None);
        }
        "car_tap" => {
            let (x, y) = (proc::float(&action["x"])?, proc::float(&action["y"])?);
            hardware_tap(x, y, proc::truthy(&action["normalized"]))?;
        }
        "car_screenshot" => {
            let output = shot_path(action, artifacts, index, "car");
            hardware_capture(&output)?;
            return Ok(Some(output));
        }
        "car_wait_stable" => {
            let mut capture = |path: &Path| hardware_capture(path);
            return Ok(Some(stable_screenshot(&mut capture, artifacts, &stem(action, index), wait_timeout(action)?)?));
        }
        "car_swipe" => {
            return Err(Stop::Fail("car_swipe is not supported by Apple CarPlay Simulator; use named taps".into()));
        }
        _ => {}
    }
    if disconnected_text(&carplay_ui_text()) {
        return Err(Stop::Void("Automaker UI / not connected".into()));
    }
    Ok(None)
}

// MARK: - Run

/// A run and what it changed, to undo at its end.
struct Flow {
    spec: Value,
    flow: PathBuf,
    target: String,
    display: Display,
    record: bool,
    artifacts: PathBuf,
    temp: PathBuf,
    screenshots: Vec<String>,
    failed_step: Option<usize>,
    result_target: Vec<(&'static str, Value)>,
    phone: Option<PhoneSim>,
    device: Option<Device>,
    recorder: Option<Child>,
    input: Option<BaguetteInput>,
    sim_udid: String,
    sim_name: String,
    sim_was_booted: bool,
    sim_window_was_open: bool,
    sim_mutated: bool,
    arm_snapshot: Option<ArmState>,
    pointers: Pointers,
    fresh_install: bool,
}

impl Flow {
    fn body(&mut self, udid: Option<&str>, device: Option<&str>) -> std::result::Result<(), Stop> {
        let app = self.spec["app"].clone();
        let actions = self.spec["actions"].as_array().cloned().unwrap_or_default();
        let size = (self.display.width, self.display.height);
        if self.target == "sim" {
            let simulator = app.get("simulator").map(proc::plain);
            let sim = resolve_simulator(udid.filter(|u| !u.is_empty()).or(simulator.as_deref()))?;
            self.sim_udid = proc::plain(&sim["udid"]);
            self.sim_name = proc::plain(&sim["name"]);
            let udid = self.sim_udid.clone();
            self.result_target = vec![("simulator", json!(udid))];
            preflight_simulator(&self.spec, &udid, &self.display, self.record)?;
            self.sim_was_booted = sim["state"] == "Booted";
            self.sim_window_was_open = sim_carplay_window_exists(&self.sim_name);
            self.sim_mutated = true;
            let (armed, current) = armed_display(&udid);
            if !armed || current != self.display.wanted() {
                self.arm_snapshot = Some(snapshot_carplay_arm_state(&udid)?);
            }
            arm_simulator(&self.spec, &udid, &self.display)?;
            ensure_simulator_ready(&udid)?;
            ensure_sim_carplay_window()?;
            require_armed_display(&udid, &self.display)?;
            if actions.iter().any(on_phone) {
                let phone = phone_flow_file(&self.spec, &udid, &self.temp)?;
                self.pointers = snapshot_session_pointers(&udid);
                simulator::start_session(&phone, false, Some(self.temp.join("fast-ui")))?;
                let (_, session) = simulator::load_session(Some(&udid))?;
                let bundle = proc::plain(&session["bundle_id"]);
                let keys: Vec<String> =
                    session["setup"]["preferences"].as_object().into_iter().flatten().map(|(k, _)| k.clone()).collect();
                self.phone = Some(PhoneSim { sim: Sim::new(&udid), session });
                let mut lease = Lease::new(&udid, &self.flow);
                lease.acquire_as_set()?;
                lease.touch("bundle_id", json!(bundle));
                if !keys.is_empty() {
                    let mut keys = keys;
                    keys.sort();
                    lease.touch("preferences", json!(keys));
                }
                if let Some(phone) = &mut self.phone {
                    phone.sim.lease = Some(lease);
                }
            }
            let input = self.input.insert(BaguetteInput::new(&udid, size.0, size.1));
            input.open()?;
        } else {
            let device = preflight_hardware(&app, device)?;
            self.result_target = vec![("device", json!(device.name)), ("udid", json!(device.udid))];
            if let Some(install) = app.get("install_path").filter(|p| proc::truthy(p)) {
                runner::install_app(&device.udid, &expanded(&proc::plain(install)).to_string_lossy())?;
                relaunch_hardware_app()?;
            }
            wait_for_hardware_window(15.0)?;
            runner::start_server(&device, false)?;
            self.device = Some(device);
        }
        if self.record {
            let info = hardware_window()?;
            let video = self.artifacts.join("carplay.mov");
            let recorder = Command::new("screencapture")
                .args(["-v", "-l", &proc::plain(&info["id"])])
                .arg(&video)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| os_error(&e, Path::new("screencapture")))?;
            self.recorder = Some(recorder);
        }
        for (index, action) in actions.iter().enumerate().map(|(i, a)| (i + 1, a)) {
            self.failed_step = Some(index);
            let shot = match (on_phone(action), self.target == "sim") {
                (true, true) => {
                    let phone = self.phone.as_mut().ok_or("no phone session")?;
                    let prompts =
                        phone.session["setup"]["optional_permission_labels"].as_array().cloned().unwrap_or_default();
                    phone.execute(action, &self.artifacts, index, &prompts)?;
                    None
                }
                (true, false) => {
                    run_phone_hardware(action, self.device.as_ref().ok_or("no iPhone")?, &self.artifacts)?;
                    None
                }
                (false, true) => {
                    let input = self.input.as_mut().ok_or("no baguette input session")?;
                    car_action_sim(action, input, &self.sim_udid, size, &self.artifacts, index)?
                }
                (false, false) => car_action_hardware(action, &self.artifacts, index)?,
            };
            if let Some(shot) = shot {
                self.screenshots.push(shot.to_string_lossy().into_owned());
            }
        }
        self.failed_step = None;
        // A run always leaves both surfaces in its artifacts, even if the authored steps omitted shots.
        let car_final = self.artifacts.join("car-final.png");
        if self.target == "sim" {
            let phone_final = self.artifacts.join("phone-final.png");
            match &mut self.phone {
                Some(phone) => {
                    let shot = json!({"type": "screenshot", "name": "phone-final.png"});
                    phone.execute(&shot, &self.artifacts, actions.len() + 1, &[])?;
                }
                None => Sim::new(&self.sim_udid).screenshot(&phone_final, None)?,
            }
            baguette_screenshot(&self.sim_udid, &car_final, Some(size))?;
        } else {
            let device = self.device.as_ref().ok_or("no iPhone")?;
            let shot = json!({"op": "action", "action": {"type": "screenshot", "name": "phone-final.png"}, "wait_for_idle": false});
            let mut response = runner::request(&device.udid, &shot, 30.0)?;
            runner::save_screenshots(&mut response, &self.artifacts)?;
            require_phone_response(&response, "final phone screenshot failed")?;
            hardware_capture(&car_final)?;
        }
        self.screenshots.push(car_final.to_string_lossy().into_owned());
        Ok(())
    }

    /// Undoes what the run changed; a failure to restore the display is added to `error`.
    fn cleanup(&mut self, failed: bool, error: &mut String) {
        if let Some(mut recorder) = self.recorder.take() {
            terminate(&recorder);
            if !ended(&mut recorder, 10.0) {
                let _ = recorder.kill();
                let _ = recorder.wait();
            }
        }
        if let Some(mut input) = self.input.take() {
            input.stop();
        }
        if let Some(mut phone) = self.phone.take() {
            let (udid, bundle) = (phone.sim.udid.clone(), phone.bundle());
            match phone.sim.lease.take() {
                Some(mut lease) => {
                    let preferences = phone.session["setup"]["preferences"].as_object().cloned().unwrap_or_default();
                    simulator::teardown(
                        &udid,
                        &bundle,
                        &lease.journal,
                        &phone.sim.previous_ui,
                        &preferences,
                        self.fresh_install,
                        false,
                    );
                    lease.release(true);
                }
                None => {
                    let _ = run(&["xcrun", "simctl", "terminate", &udid, &bundle], false, 60.0);
                }
            }
        }
        restore_files(&self.pointers);
        if failed && self.sim_mutated {
            self.undo_sim(error);
        }
        let _ = std::fs::remove_dir_all(&self.temp);
    }

    /// After a failure: the display, the CarPlay window and the boot state as they were.
    fn undo_sim(&mut self, error: &mut String) {
        if let Some(snapshot) = &self.arm_snapshot
            && let Err(e) = restore_carplay_arm_state(snapshot, &self.sim_udid, self.sim_was_booted)
        {
            *error = format!("{error}; failed to restore CarPlay display: {e}");
        }
        if !self.sim_window_was_open && sim_carplay_window_exists(&self.sim_name) {
            close_sim_carplay_window(&self.sim_name);
        }
        if !self.sim_was_booted {
            let _ = run(&["xcrun", "simctl", "shutdown", &self.sim_udid], false, 30.0);
        }
    }
}

fn temp_dir() -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!("fast-carplay-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| os_error(&e, &dir))?;
    Ok(dir)
}

struct Request<'a> {
    flow: PathBuf,
    target: &'a str,
    udid: Option<&'a str>,
    device: Option<&'a str>,
    record: bool,
    artifacts_root: Option<&'a str>,
    display: Option<&'a str>,
}

fn run_flow(r: &Request) -> Result<i32> {
    let started = Instant::now();
    let spec = load_flow(&r.flow)?;
    let display = flow_display(&spec, r.display)?;
    let mut name = proc::plain(&spec["name"]);
    if display.tag != "widescreen" {
        name += &format!("@cp-{}", display.tag);
    }
    let case = spec.get("case").map_or(String::new(), proc::plain);
    let app = &spec["app"];
    let base = r.flow.parent().unwrap_or(Path::new("/"));
    let project_root = match app.get("project_root") {
        Some(root) => resolved(&expanded(&proc::plain(root))),
        None => resolved(base),
    };
    let root = r.artifacts_root.map_or_else(|| project_root.join("build/fast-carplay"), expanded);
    let artifacts =
        resolved(&root).join(&name).join(format!("{}-{}", simulator::now("+%Y%m%d-%H%M%S"), std::process::id()));
    std::fs::create_dir_all(&artifacts).map_err(|e| os_error(&e, &artifacts))?;
    let prebuilt = app.get("prebuilt").is_some_and(proc::truthy);
    let fresh_install = spec["setup"].get("fresh_install").map_or(!prebuilt, proc::truthy);
    let mut flow = Flow {
        spec,
        flow: r.flow.clone(),
        target: r.target.into(),
        display,
        record: r.record,
        artifacts: artifacts.clone(),
        temp: temp_dir()?,
        screenshots: Vec::new(),
        failed_step: None,
        result_target: Vec::new(),
        phone: None,
        device: None,
        recorder: None,
        input: None,
        sim_udid: String::new(),
        sim_name: String::new(),
        sim_was_booted: true,
        sim_window_was_open: false,
        sim_mutated: false,
        arm_snapshot: None,
        pointers: Vec::new(),
        fresh_install,
    };
    let (status, mut error) = match flow.body(r.udid, r.device) {
        Ok(()) => ("pass", String::new()),
        Err(Stop::Void(e)) => ("void", e),
        Err(Stop::Fail(e)) => ("fail", e),
    };
    flow.cleanup(status == "fail", &mut error);
    let total = proc::rounded(started.elapsed().as_secs_f64(), 1);
    let mut payload = json!({
        "status": status, "task": name, "case": case, "target": r.target, "display": flow.display.tag,
        "total_seconds": total, "artifacts": artifacts.to_string_lossy(), "screenshots": flow.screenshots,
    });
    for (key, value) in &flow.result_target {
        payload[*key] = value.clone();
    }
    if !error.is_empty() {
        payload["step"] = json!(flow.failed_step);
        payload["error"] = json!(error);
    }
    let metrics = artifacts.join("metrics.json");
    let text = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n";
    std::fs::write(&metrics, text).map_err(|e| os_error(&e, &metrics))?;
    let mut suffix = if case.is_empty() { String::new() } else { format!(" case={case}") };
    if let Some(step) = flow.failed_step {
        suffix += &format!(" step={step}");
    }
    if !error.is_empty() {
        suffix += &format!(" error={error}");
    }
    let line = format!(
        "{} task={name}{suffix} target={} total={total:?}s artifacts={}",
        status.to_uppercase(),
        r.target,
        link(&artifacts)
    );
    if status == "fail" {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
    Ok(if status == "fail" { 1 } else { 0 })
}

// MARK: - Arguments

/// `Err` is the code to exit with: the help was asked for, or the usage is wrong.
fn arguments<'a>(
    args: &'a [String],
    usage: &str,
    help: &str,
    command: &str,
    valued: &[&str],
    flags: &[&str],
) -> std::result::Result<(Vec<&'a str>, Vec<(String, String)>), i32> {
    let refused = |usage: &str, prog: &str, why: String| {
        eprintln!("{usage}\n{prog}: error: {why}");
        2
    };
    let prog = format!("anytap carplay {command}");
    let (mut words, mut options) = (Vec::new(), Vec::new());
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        if !a.starts_with('-') || a == "-" {
            words.push(a.as_str());
            continue;
        }
        let (name, inline) = a.split_once('=').map_or((a.as_str(), None), |(n, v)| (n, Some(v.to_owned())));
        if name == "-h" || name == "--help" {
            println!("{usage}{help}");
            return Err(0);
        } else if flags.contains(&name) && inline.is_none() {
            options.push((name.to_owned(), String::new()));
        } else if valued.contains(&name) {
            let next = || rest.next().filter(|v| !v.starts_with('-') || v.as_str() == "-").cloned();
            match inline.or_else(next) {
                Some(value) => options.push((name.to_owned(), value)),
                None => return Err(refused(usage, &prog, format!("argument {name}: expected one argument"))),
            }
        } else {
            return Err(refused(USAGE, "anytap carplay", format!("unrecognized arguments: {a}")));
        }
    }
    let target = options.iter().rev().find(|(n, _)| n == "--target").map(|(_, v)| v.as_str());
    if let Some(target) = target.filter(|t| !["sim", "hardware"].contains(t)) {
        let why = format!("argument --target: invalid choice: '{target}' (choose from 'sim', 'hardware')");
        return Err(refused(usage, &prog, why));
    }
    let wants_flow = command == "run";
    let mut missing = Vec::new();
    if wants_flow && words.is_empty() {
        missing.push("flow");
    }
    if target.is_none() {
        missing.push("--target");
    }
    if !missing.is_empty() {
        return Err(refused(usage, &prog, format!("the following arguments are required: {}", missing.join(", "))));
    }
    let most = usize::from(wants_flow);
    if words.len() > most {
        return Err(refused(USAGE, "anytap carplay", format!("unrecognized arguments: {}", words[most..].join(" "))));
    }
    Ok((words, options))
}

pub fn main(args: &[String]) -> Result<i32> {
    let command = args.first().map(String::as_str);
    let (usage, help, valued, flags): (_, _, &[&str], &[&str]) = match command {
        None => {
            eprintln!("{USAGE}\nanytap carplay: error: the following arguments are required: command");
            return Ok(2);
        }
        Some("-h" | "--help") => {
            println!("{HELP}");
            return Ok(0);
        }
        Some("doctor") => (DOCTOR_USAGE, DOCTOR_HELP, &["--target", "--udid", "--device", "--display"], &[]),
        Some("run") => {
            (RUN_USAGE, RUN_HELP, &["--target", "--udid", "--device", "--display", "--artifacts-root"], &["--record"])
        }
        Some(other) => {
            eprintln!(
                "{USAGE}\nanytap carplay: error: argument command: invalid choice: {} (choose from 'doctor', 'run')",
                proc::quoted(other)
            );
            return Ok(2);
        }
    };
    let command = command.unwrap_or_default();
    let (words, options) = match arguments(&args[1..], usage, help, command, valued, flags) {
        Ok(parsed) => parsed,
        Err(code) => return Ok(code),
    };
    let get = |name: &str| options.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let target = get("--target").unwrap_or_default();
    if command == "doctor" {
        return doctor(target, get("--udid"), get("--device"), get("--display").unwrap_or("widescreen"));
    }
    let display = get("--display");
    if display.is_some_and(|d| d.contains(',')) {
        return Err("--display takes one value; run the command twice only when both sizes were requested".into());
    }
    let request = Request {
        flow: resolved(&expanded(words[0])),
        target,
        udid: get("--udid"),
        device: get("--device"),
        record: options.iter().any(|(n, _)| n == "--record"),
        artifacts_root: get("--artifacts-root"),
        display,
    };
    run_flow(&request)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("anytap-carplay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn display(tag: &str, width: u64, height: u64, scale: f64) -> Display {
        Display { tag: tag.into(), width, height, scale }
    }

    fn ok() -> Output {
        Output::default()
    }

    fn said(out: &str) -> Output {
        Output { out: out.into(), ..Output::default() }
    }

    #[test]
    fn armed_display_normalizes_plist_real_scale() {
        let dir = temp("armed");
        let path = dir.join("display.plist");
        let mut data = plist::Dictionary::new();
        data.insert("stark".into(), true.into());
        data.insert("width".into(), 1920.into());
        data.insert("height".into(), 720.into());
        data.insert("scale".into(), 2.0.into());
        plist::Value::Dictionary(data).to_file_xml(&path).unwrap();
        assert_eq!(armed_at(&path), (true, "1920x720@2".into()));
        assert!(armed_at(&dir.join("none.plist")).1.starts_with("missing or invalid "));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn presets_custom_and_bad_displays() {
        assert_eq!(parse_display("widescreen"), Ok(display("widescreen", 1920, 720, 2.0)));
        assert_eq!(parse_display("standard"), Ok(display("standard", 800, 480, 2.0)));
        assert_eq!(parse_display("HD "), Ok(display("hd", 1280, 720, 2.0)));
        assert_eq!(parse_display("720x480@1"), Ok(display("720x480@1", 720, 480, 1.0)));
        assert_eq!(parse_display("1920x720@1.5"), Ok(display("1920x720@1.5", 1920, 720, 1.5)));
        for bad in ["small", "1920*720", "100x100@2", "800x480@0"] {
            assert!(parse_display(bad).is_err(), "{bad}");
        }
        assert_eq!(display("x", 800, 480, 2.0).wanted(), "800x480@2");
    }

    #[test]
    fn flow_default_and_override() {
        let tag = |spec: Value, chosen| flow_display(&spec, chosen).map(|d| d.tag);
        assert_eq!(tag(json!({"setup": {}}), None), Ok("widescreen".into()));
        assert_eq!(tag(json!({"setup": {"carplay_display": "standard"}}), None), Ok("standard".into()));
        assert_eq!(tag(json!({"setup": {"carplay_display": "standard"}}), Some("hd")), Ok("hd".into()));
        assert_eq!(tag(json!({"setup": {"carplay_size": [720, 480, 1]}}), None), Ok("720x480@1".into()));
        assert!(tag(json!({"setup": {"carplay_size": [720, 480]}}), None).unwrap_err().contains("carplay_size"));
    }

    fn flow_error(spec: Value) -> String {
        let dir = temp("flow");
        let path = dir.join("flow.json");
        std::fs::write(&path, spec.to_string()).unwrap();
        let result = load_flow(&path).err().unwrap_or_default();
        std::fs::remove_dir_all(dir).unwrap();
        result
    }

    #[test]
    fn flows_are_checked() {
        assert_eq!(flow_error(json!({"version": 1, "name": "x", "actions": [{"type": "launch"}]})), "");
        let car = |step: Value| flow_error(json!({"version": 1, "name": "x", "actions": [step]}));
        assert!(car(json!({"surface": "car", "type": "car_tap", "x": 1, "y": 1})).contains("needs name or comment"));
        assert!(
            car(json!({"surface": "car", "type": "tap_label", "name": "bad"}))
                .contains("unsupported car action 'tap_label'")
        );
        assert!(car(json!({"surface": "dash", "type": "tap"})).contains("surface must be phone or car"));
        // Phone steps go through the shared guard.
        assert!(car(json!({"type": "tap_label", "expect": "About"})).contains("expect must be a selector object"));
        assert_eq!(flow_error(json!({"version": 2})), "flow version must be 1");
        assert!(
            load_flow(Path::new("/nonexistent.json"))
                .unwrap_err()
                .ends_with("[Errno 2] No such file or directory: '/nonexistent.json'")
        );
    }

    #[test]
    fn coordinates_accept_pixels_and_normalized_values() {
        assert_eq!(coordinate(&json!(960), 1920, "x"), Ok(960));
        assert_eq!(coordinate(&json!(0.5), 1920, "x"), Ok(960));
        assert_eq!(coordinate(&json!(1921), 1920, "x"), Err("x=1921 is outside 0..1920".into()));
        assert_eq!(coordinate(&Value::Null, 1920, "x"), Err("x must be a number".into()));
    }

    #[test]
    fn sim_taps_and_swipes_carry_the_display_pixels() {
        let tap = json!({"surface": "car", "type": "car_tap", "name": "card", "x": 0.5, "y": 0.5});
        assert_eq!(
            car_event(&tap, 800, 480),
            Ok(json!({"type": "tap", "x": 400, "y": 240, "width": 800, "height": 480}))
        );
        let swipe =
            json!({"type": "car_swipe", "name": "next", "x1": 0.9, "y1": 240, "x2": 0.1, "y2": 240, "duration": 0.5});
        assert_eq!(
            car_event(&swipe, 800, 480).map(|e| e.to_string()),
            Ok(r#"{"type":"swipe","startX":720,"startY":240,"endX":80,"endY":240,"width":800,"height":480,"duration":0.5}"#.into())
        );
    }

    #[test]
    fn missing_baguette_names_the_exact_installer_command() {
        assert!(BAGUETTE_INSTALL_HINT.contains("anytap tools install baguette"));
        let dir = temp("which");
        let tool = dir.join("tool");
        std::fs::write(&tool, "").unwrap();
        assert_eq!(which(&tool.to_string_lossy()), None);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(which(&tool.to_string_lossy()), Some(tool.clone()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stand-in for baguette: `script` is its shell body.
    fn fake_baguette(dir: &Path, script: &str) -> BaguetteInput {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("baguette");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut input = BaguetteInput::new("U", 800, 480);
        input.binary = path.to_string_lossy().into_owned();
        input
    }

    #[test]
    fn input_waits_for_the_ack_after_a_startup_diagnostic() {
        let dir = temp("ack");
        let mut input = fake_baguette(
            &dir,
            r#"echo "[baguette] Input session started, reading from stdin" >&2
while read line; do sleep 0.1; echo "{\"ok\":true}"; done"#,
        );
        input.start().unwrap();
        input.write(&json!({"type": "tap"})).unwrap();
        input.write(&json!({"type": "tap"})).unwrap();
        input.stop();
        let mut refused = fake_baguette(&dir, r#"read line; echo '{"ok":false,"error":"no display"}'; cat >/dev/null"#);
        refused.start().unwrap();
        assert_eq!(refused.write(&json!({"type": "tap"})), Err("baguette input: no display".into()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_heals_reattaches_and_restarts_once() {
        let dir = temp("heal");
        let marker = dir.join("started");
        let script = format!(
            r#"if [ ! -e "{0}" ]; then touch "{0}"; echo "first start dies" >&2; exit 0; fi
while read line; do echo '{{"ok":true}}'; done"#,
            marker.display()
        );
        let mut input = fake_baguette(&dir, &script);
        proc::tests::fake(|_| Ok(ok()));
        input.open().unwrap();
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c[1..].join(" ")).collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], "heal --udid U");
        assert!(calls[1].starts_with("-e ") && calls[1].contains("\"Disabled\""), "{calls:?}");
        input.stop();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_cleanup_kills_a_process_that_ignores_terminate() {
        let dir = temp("kill");
        let mut input = fake_baguette(&dir, "trap '' TERM\nexec 0<&-\nwhile true; do sleep 0.1; done");
        input.start().unwrap();
        let began = Instant::now();
        input.stop();
        assert!(input.child.is_none() && began.elapsed() >= Duration::from_secs(6));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_framebuffer_heals_reattaches_and_retries_screenshot_once() {
        let dir = temp("heal-shot");
        let output = dir.join("shot.png");
        let written = output.clone();
        let mut shots = 0;
        proc::tests::fake(move |args| {
            if args.iter().any(|a| a == "screenshot") {
                shots += 1;
                if shots == 1 {
                    return Ok(Output { code: 1, err: "no CarPlay framebuffer is attached".into(), ..ok() });
                }
                std::fs::write(&written, b"png").unwrap();
            }
            Ok(ok())
        });
        shoot("/baguette", "U", &output, None).unwrap();
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c[..2].join(" ")).collect();
        assert_eq!(calls, ["/baguette screenshot", "/baguette heal", "osascript -e", "/baguette screenshot"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn screenshot_rejects_a_framebuffer_with_the_wrong_size() {
        let dir = temp("size");
        let output = dir.join("shot.png");
        let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        png.extend(1920u32.to_be_bytes());
        png.extend(720u32.to_be_bytes());
        std::fs::write(&output, png).unwrap();
        proc::tests::fake(|_| Ok(ok()));
        let error = shoot("/baguette", "U", &output, Some((800, 480))).unwrap_err();
        assert!(error.contains("1920x720, requested 800x480"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wait_stable_requires_two_identical_captures() {
        let dir = temp("stable");
        let mut frames = [b"one", b"two", b"two"].into_iter();
        proc::tests::fake(|_| Ok(ok()));
        let mut capture = |path: &Path| std::fs::write(path, frames.next().unwrap()).map_err(|e| e.to_string());
        let shot = stable_screenshot(&mut capture, &dir, "stable", 5.0).unwrap();
        assert_eq!(std::fs::read(&shot).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hardware_window_helper_excludes_xcode_simulator_carplay() {
        assert!(WINDOW_HELPER.contains(r#"owner == "CarPlay Simulator""#));
        assert!(!WINDOW_HELPER.contains(r#"owner == "Simulator""#));
    }

    #[test]
    fn automaker_ui_reads_as_disconnected() {
        assert!(disconnected_text(" Automaker UI "));
        assert!(disconnected_text("Disconnected"));
        assert!(!disconnected_text("Disconnected Connected"));
        assert!(!disconnected_text("Connected"));
    }

    #[test]
    fn failed_final_phone_screenshot_is_a_flow_error() {
        let failed = json!({"status": "fail", "error": "iPhone is locked"});
        assert_eq!(require_phone_response(&failed, "fallback"), Err("iPhone is locked".into()));
        assert_eq!(require_phone_response(&json!({"status": "fail"}), "fallback"), Err("fallback".into()));
        assert_eq!(require_phone_response(&json!({"status": "pass"}), "fallback"), Ok(()));
    }

    #[test]
    fn iphones_match_a_part_of_their_record() {
        let phone = Device { udid: "0001-AB".into(), name: "Test Phone".into(), connected: true, ..Device::default() };
        let text = device_text(&phone);
        assert!(text.starts_with(r#"{"udid": "0001-AB", "name": "Test Phone""#), "{text}");
        assert!(text.contains("Phone") && text.contains("AB") && !text.contains("Other"));
    }

    #[test]
    fn arm_snapshot_captures_display_defaults_and_running_app() {
        let dir = temp("snapshot");
        let path = dir.join("extended_display.plist");
        std::fs::write(&path, b"previous").unwrap();
        let mut domain = plist::Dictionary::new();
        domain.insert(
            "CarPlayConfig".into(),
            plist::Value::Dictionary([("width".to_owned(), plist::Value::from(800))].into_iter().collect()),
        );
        domain.insert("CarPlayExtraOptions".into(), false.into());
        domain.insert("DevicePreferences.U.SimulatorExternalDisplay".into(), 42.into());
        let mut xml = Vec::new();
        plist::Value::Dictionary(domain.clone()).to_writer_xml(&mut xml).unwrap();
        let xml = String::from_utf8(xml).unwrap();
        proc::tests::fake(move |args| Ok(if args[0] == "defaults" { said(&xml) } else { ok() }));
        let snapshot = snapshot_at(&path, "U").unwrap();
        assert_eq!(snapshot.extended_display.as_deref(), Some(&b"previous"[..]));
        assert_eq!(snapshot.defaults[0], ("CarPlayConfig".into(), domain.get("CarPlayConfig").cloned()));
        assert_eq!(snapshot.defaults[2].1, Some(42.into()));
        assert!(snapshot.simulator_app_running);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_reinstates_display_defaults_boot_state_and_simulator_app() {
        let dir = temp("restore");
        let path = dir.join("extended_display.plist");
        std::fs::write(&path, b"changed").unwrap();
        let old: plist::Value =
            plist::Value::Dictionary([("width".to_owned(), plist::Value::from(800))].into_iter().collect());
        let snapshot = ArmState {
            extended_display: Some(b"previous".to_vec()),
            defaults: vec![
                ("CarPlayConfig".into(), Some(old.clone())),
                ("CarPlayExtraOptions".into(), None),
                ("DevicePreferences.U.SimulatorExternalDisplay".into(), None),
            ],
            simulator_app_running: true,
        };
        let mut current = plist::Dictionary::new();
        current.insert("CarPlayConfig".into(), 1.into());
        current.insert("CarPlayExtraOptions".into(), true.into());
        current.insert("DevicePreferences.U.SimulatorExternalDisplay".into(), 2714.into());
        current.insert("Unrelated".into(), "preserved".into());
        let restored = restored_defaults(current, &snapshot);
        assert_eq!(restored.get("CarPlayConfig"), Some(&old));
        assert_eq!(restored.get("Unrelated"), Some(&"preserved".into()));
        assert_eq!(restored.len(), 2);
        proc::tests::fake(|args| Ok(if args[0] == "osascript" { said("not-running\n") } else { ok() }));
        restore_at(&snapshot, &path, "U", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c.join(" ")).collect();
        assert!(calls[0].starts_with("osascript -e "));
        for wanted in ["xcrun simctl shutdown U", "defaults import com.apple.iphonesimulator -", "xcrun simctl boot U"]
        {
            assert!(calls.iter().any(|c| c == wanted), "{wanted}: {calls:?}");
        }
        assert!(calls.last().unwrap().starts_with("open -a "));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_carplay_traverses_io_submenu_only_without_a_window() {
        let io = OPEN_CARPLAY.find(r#"click menu "I/O""#).unwrap();
        let external = OPEN_CARPLAY.find(r#"click menu item "External Displays""#).unwrap();
        let carplay = OPEN_CARPLAY.find(r#"click menu item "CarPlay…""#).unwrap();
        assert!(io < external && external < carplay);
        assert!(OPEN_CARPLAY.find("if not hasCarPlay").unwrap() < io);
        proc::tests::fake(|_| Ok(said("true\n")));
        ensure_sim_carplay_window().unwrap();
        proc::tests::fake(|_| Ok(Output { code: 1, ..ok() }));
        assert!(ensure_sim_carplay_window().unwrap_err().contains("allow Accessibility"));
    }

    #[test]
    fn matching_display_boots_without_rearming() {
        proc::tests::fake(|_| Ok(ok()));
        ensure_simulator_ready("UDID").unwrap();
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c.join(" ")).collect();
        assert_eq!(calls[0], "xcrun simctl boot UDID");
        assert!(calls.iter().any(|c| c.ends_with("--args -CurrentDeviceUDID UDID")));
        assert!(!calls.iter().any(|c| c.starts_with("osascript")));
    }

    #[test]
    fn arming_runs_the_script_only_for_another_size() {
        let dir = temp("arm");
        let script = dir.join("arm.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let spec = json!({"setup": {"carplay_arm_script": script}});
        let standard = display("standard", 800, 480, 2.0);
        proc::tests::fake(|_| Ok(said("not-running\n")));
        arm_with(
            &json!({"setup": {"carplay_arm_script": "/not/needed"}}),
            (true, "800x480@2".into()),
            "UDID",
            &standard,
        )
        .unwrap();
        assert!(proc::tests::calls().is_empty());
        arm_with(&spec, (true, "1920x720@2".into()), "UDID", &standard).unwrap();
        let calls = proc::tests::calls();
        assert_eq!(calls[0][0], "osascript");
        let real = std::fs::canonicalize(&script).unwrap().to_string_lossy().into_owned();
        assert_eq!(calls[1], [real.as_str(), "UDID", "800", "480", "2"]);
        let missing =
            arm_with(&json!({"setup": {}}), (false, "missing".into()), "UDID", &display("widescreen", 1920, 720, 2.0));
        assert!(missing.unwrap_err().contains("not armed"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rearm_refuses_to_close_a_non_agent_simulator_window() {
        proc::tests::fake(|_| Ok(said("unsafe:iPhone 17 Pro\n")));
        assert!(
            quit_simulator_app_for_rearm().unwrap_err().contains("non-agent Simulator window is open (iPhone 17 Pro)")
        );
        proc::tests::fake(|_| Ok(said("not-running\n")));
        quit_simulator_app_for_rearm().unwrap();
        assert!(proc::tests::calls()[0][2].contains(r#"windowName is not "TV Out Extended Setup""#));
    }

    #[test]
    fn opened_display_must_match_the_requested_size() {
        proc::tests::fake(|_| Ok(ok()));
        let mut read = || (true, "1920x720@2".to_owned());
        let error = armed_within(&mut read, &display("standard", 800, 480, 2.0), 0.0).unwrap_err();
        assert_eq!(error, "CarPlay display opened as 1920x720@2, requested 800x480@2");
        let mut reads = [(false, String::new()), (true, "800x480@2".to_owned())].into_iter();
        armed_within(&mut || reads.next().unwrap(), &display("standard", 800, 480, 2.0), 5.0).unwrap();
    }

    #[test]
    fn carplay_restores_current_and_per_udid_session_pointers() {
        let dir = temp("pointers");
        let (current, per_udid) = (dir.join("current"), dir.join("U"));
        std::fs::write(&current, b"previous-current").unwrap();
        let snapshot = snapshot_files(&[current.clone(), per_udid.clone()]);
        std::fs::write(&current, b"carplay-current").unwrap();
        std::fs::write(&per_udid, b"carplay-U").unwrap();
        restore_files(&snapshot);
        assert_eq!(std::fs::read(&current).unwrap(), b"previous-current");
        assert!(!per_udid.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_phone_session_flow_has_no_steps_and_names_the_simulator() {
        let dir = temp("phone");
        let spec = json!({"version": 1, "name": "x", "case": "C-1", "app": {"bundle_id": "com.example"}, "actions": [{"type": "launch"}]});
        let path = phone_flow_file(&spec, "SIM", &dir).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            written,
            json!({"version": 1, "name": "x", "app": {"bundle_id": "com.example", "simulator": "SIM"}, "actions": []})
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn sim_flow(dir: &Path) -> PathBuf {
        let path = dir.join("flow.json");
        let app =
            json!({"project_root": dir, "bundle_id": "com.example", "prebuilt": true, "simulator": "agent-tmp-test"});
        let spec = json!({"version": 1, "name": "regression", "app": app, "actions": [{"surface": "car", "type": "car_screenshot", "name": "car"}]});
        std::fs::write(&path, spec.to_string()).unwrap();
        path
    }

    #[test]
    fn sim_record_is_rejected_before_arm_or_boot() {
        let dir = temp("record");
        let flow = sim_flow(&dir);
        let listed = json!({"devices": {"com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
            {"udid": "U", "name": "agent-tmp-test", "state": "Shutdown"},
        ]}});
        proc::tests::fake(move |args| Ok(if args[1] == "simctl" { said(&listed.to_string()) } else { ok() }));
        let artifacts = dir.join("artifacts").to_string_lossy().into_owned();
        let request = Request {
            flow: flow.clone(),
            target: "sim",
            udid: Some("U"),
            device: None,
            record: true,
            artifacts_root: Some(&artifacts),
            display: None,
        };
        assert_eq!(run_flow(&request), Ok(1));
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c.join(" ")).collect();
        assert_eq!(calls, ["xcrun simctl list devices available --json"]);
        let task = dir.join("artifacts/regression");
        let run = std::fs::read_dir(&task).unwrap().next().unwrap().unwrap().path();
        let metrics: Value = serde_json::from_slice(&std::fs::read(run.join("metrics.json")).unwrap()).unwrap();
        assert!(metrics["error"].as_str().unwrap().contains("--record is not supported for --target sim"));
        assert_eq!((metrics["status"].as_str(), metrics["simulator"].as_str()), (Some("fail"), Some("U")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_run_closes_its_car_window_and_shuts_down_the_sim_it_booted() {
        let dir = temp("undo");
        let mut flow = Flow {
            spec: json!({}),
            flow: dir.join("flow.json"),
            target: "sim".into(),
            display: display("widescreen", 1920, 720, 2.0),
            record: false,
            artifacts: dir.clone(),
            temp: dir.join("tmp"),
            screenshots: Vec::new(),
            failed_step: None,
            result_target: Vec::new(),
            phone: None,
            device: None,
            recorder: None,
            input: None,
            sim_udid: "U".into(),
            sim_name: "agent-tmp-test".into(),
            sim_was_booted: false,
            sim_window_was_open: false,
            sim_mutated: true,
            arm_snapshot: None,
            pointers: Vec::new(),
            fresh_install: false,
        };
        proc::tests::fake(|_| Ok(said("true\n")));
        let mut error = "window failed".to_owned();
        flow.cleanup(true, &mut error);
        let calls = proc::tests::calls();
        assert_eq!(calls.len(), 3);
        assert!(calls[1][2].contains("AXClose") && calls[1][3] == "agent-tmp-test");
        assert_eq!(calls[2].join(" "), "xcrun simctl shutdown U");
        proc::tests::fake(|_| Ok(ok()));
        flow.cleanup(false, &mut error);
        assert!(proc::tests::calls().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn usage_errors_exit_2() {
        let words = |list: &[&str]| proc::words(list);
        assert_eq!(main(&[]), Ok(2));
        assert_eq!(main(&words(&["bogus"])), Ok(2));
        assert_eq!(main(&words(&["doctor"])), Ok(2));
        assert_eq!(main(&words(&["doctor", "--target", "x"])), Ok(2));
        assert_eq!(main(&words(&["run", "--target", "sim"])), Ok(2));
        assert_eq!(main(&words(&["run", "f.json", "--target=sim", "--bogus"])), Ok(2));
        assert_eq!(main(&words(&["run", "--help"])), Ok(0));
        let display = main(&words(&["run", "f.json", "--target", "sim", "--display", "a,b"])).unwrap_err();
        assert!(display.starts_with("--display takes one value"));
    }
}
