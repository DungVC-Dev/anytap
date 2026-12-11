//! The iPhones, what each needs before a run, and the signed build of engines/device-runner for it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{cache, now, server, shown, truthy, variable};
use crate::cli::home;
use crate::phone::Result;

pub(super) const TEST_TARGET: &str = "FastDeviceUITests";
const PREFLIGHT_SECONDS: f64 = 3.0;

#[derive(Clone, Default, Debug)]
pub(crate) struct Device {
    pub udid: String,
    pub name: String,
    pub os: String,
    pub connected: bool,
    /// "wired", or "localNetwork" for Wi-Fi.
    pub transport: String,
    /// What `devicectl list devices` said of its readiness.
    pub details: Value,
    /// Its runner has just answered.
    pub serving: bool,
    pub developer_dir: Option<String>,
}

impl Device {
    /// As the state file keeps it.
    pub(super) fn known(&self) -> Value {
        let transport = if self.transport.is_empty() { Value::Null } else { json!(self.transport) };
        json!({"udid": self.udid, "name": self.name, "os": self.os, "connected": self.connected, "transport": transport})
    }

    fn from_known(v: &Value) -> Self {
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        Device {
            udid: text("udid"),
            name: text("name"),
            os: text("os"),
            connected: v["connected"] == true,
            transport: text("transport"),
            ..Device::default()
        }
    }
}

// MARK: - Subprocesses

pub(super) struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(super) fn output(command: &mut Command) -> Result<Output> {
    let out = command.output().map_err(|e| format!("{}: {e}", command.get_program().to_string_lossy()))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    Ok(Output { ok: out.status.success(), stdout: text(&out.stdout), stderr: text(&out.stderr) })
}

/// What a command that must succeed printed.
pub(super) fn run(command: &mut Command) -> Result<String> {
    let out = output(command)?;
    if out.ok {
        return Ok(out.stdout);
    }
    let said = if out.stderr.is_empty() { &out.stdout } else { &out.stderr };
    let lines: Vec<&str> = said.trim().lines().collect();
    let name: Vec<_> = [command.get_program()].into_iter().chain(command.get_args().take(2)).map(|a| a.to_string_lossy()).collect();
    Err(format!("{} failed: {}", name.join(" "), lines[lines.len().saturating_sub(8)..].join(" | ")))
}

/// What devicectl answers as JSON.
pub(super) fn devicectl(args: &[&str]) -> Result<Value> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let file = std::env::temp_dir().join(format!("anytap-devicectl-{}-{n}.json", std::process::id()));
    let said = run(Command::new("xcrun").arg("devicectl").args(args).arg("--json-output").arg(&file));
    let text = std::fs::read(&file);
    let _ = std::fs::remove_file(&file);
    said?;
    serde_json::from_slice(&text.unwrap_or_default()).map_err(|e| format!("devicectl's answer is not JSON: {e}"))
}

fn files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect()
}

/// Everything below a folder; links are not followed.
fn below(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for path in files(dir) {
        if path.is_dir() && !path.is_symlink() {
            found.extend(below(&path));
        }
        found.push(path);
    }
    found
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn failed(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

// MARK: - Devices

pub(super) fn listed() -> Result<Vec<Value>> {
    let mut said = devicectl(&["list", "devices"])?;
    match said["result"]["devices"].take() {
        Value::Array(devices) => Ok(devices),
        _ => Err("devicectl did not list the devices".into()),
    }
}

fn physical(devices: &[Value]) -> Vec<Device> {
    let iphones = devices.iter().filter(|d| {
        d["hardwareProperties"]["reality"] == "physical" && d["hardwareProperties"]["platform"] == "iOS"
    });
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    iphones
        .map(|d| Device {
            udid: text(&d["hardwareProperties"]["udid"]),
            name: text(&d["deviceProperties"]["name"]),
            os: Some(text(&d["deviceProperties"]["osVersionNumber"])).filter(|o| !o.is_empty()).unwrap_or("0".into()),
            connected: d["connectionProperties"]["tunnelState"] == "connected",
            transport: text(&d["connectionProperties"]["transportType"]),
            details: json!({
                "connectionProperties": d["connectionProperties"], "deviceProperties": d["deviceProperties"],
            }),
            ..Device::default()
        })
        .collect()
}

pub(crate) fn physical_devices() -> Result<Vec<Device>> {
    Ok(physical(&listed()?))
}

/// The iPhones a `serve` was started for, from its state files.
fn serving_devices() -> Vec<Device> {
    let states = files(&cache()).into_iter().filter(|p| file_name(p).starts_with("server-") && p.extension().is_some_and(|e| e == "json"));
    states
        .filter_map(|p| serde_json::from_slice::<Value>(&std::fs::read(p).ok()?).ok())
        .map(|state| Device::from_known(&state["device"]))
        .filter(|d| !d.udid.is_empty())
        .collect()
}

/// The iPhone `--device` or FAST_DEVICE names. One whose runner answers comes from its state file:
/// `devicectl list devices` takes up to a second.
pub(crate) fn resolve_device(requested: Option<&str>) -> Result<Device> {
    let wanted = requested.filter(|r| !r.is_empty()).map(str::to_owned).or_else(|| variable("FAST_DEVICE"));
    if let Some(wanted) = &wanted {
        // Not a part of a name: it may also match an iPhone that is connected but not serving.
        let mut known = serving_devices();
        known.retain(|d| d.udid == *wanted || d.name == *wanted);
        if let [device] = &mut known[..]
            && server::alive(&device.udid)
        {
            device.serving = true;
            return Ok(device.clone());
        }
    }
    pick(wanted.as_deref(), physical_devices()?)
}

fn pick(requested: Option<&str>, devices: Vec<Device>) -> Result<Device> {
    if let Some(wanted) = requested {
        if let Some(device) = devices.iter().find(|d| d.udid == wanted || d.name == wanted) {
            return Ok(device.clone());
        }
        let names = |l: &[&Device]| quoted(l.iter().map(|d| d.name.clone()));
        let part: Vec<&Device> = devices.iter().filter(|d| d.name.to_lowercase().contains(&wanted.to_lowercase())).collect();
        return match &part[..] {
            [one] => Ok((*one).clone()),
            [] => Err(format!("device '{wanted}' not found; known: {}", names(&devices.iter().collect::<Vec<_>>()))),
            several => Err(format!(
                "device '{wanted}' matches {} iPhones: {}; pass the full name or UDID",
                several.len(),
                names(several)
            )),
        };
    }
    let connected: Vec<&Device> = devices.iter().filter(|d| d.connected).collect();
    // Wi-Fi is slower and can drop in the middle of a run.
    let wired: Vec<&Device> = connected.iter().copied().filter(|d| d.transport == "wired").collect();
    let (pool, kind) = if wired.is_empty() { (connected, "connected (Wi-Fi)") } else { (wired, "USB-connected") };
    if let [one] = &pool[..] {
        return Ok((*one).clone());
    }
    let names = quoted(pool.iter().map(|d| format!("{} ({}, iOS {})", d.name, d.udid, d.os)));
    Err(format!("pass --device: {} {kind} iPhones {names}", pool.len()))
}

/// `['a', 'b']`
fn quoted(words: impl Iterator<Item = String>) -> String {
    let quote = |w: String| if w.contains('\'') && !w.contains('"') { format!("\"{w}\"") } else { format!("'{}'", w.replace('\'', "\\'")) };
    format!("[{}]", words.map(quote).collect::<Vec<_>>().join(", "))
}

fn device_details(udid: &str) -> Result<Value> {
    Ok(devicectl(&["device", "info", "details", "--device", udid])?["result"].take())
}

/// Read once, and shared for a moment by the commands that follow.
fn readiness_details(cache: &Path, device: &Device) -> Result<Value> {
    let safe: String =
        device.udid.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    let path = cache.join(format!("preflight-{safe}.json"));
    let details = if device.details.as_object().is_some_and(|d| !d.is_empty()) {
        device.details.clone()
    } else {
        let kept: Option<Value> = std::fs::read(&path).ok().and_then(|t| serde_json::from_slice(&t).ok());
        if let Some(kept) = kept
            && kept["checked_at"].as_f64().is_some_and(|at| now() - at <= PREFLIGHT_SECONDS)
            && kept["details"].is_object()
        {
            return Ok(kept["details"].clone());
        }
        device_details(&device.udid)?
    };
    let _ = std::fs::create_dir_all(cache);
    let _ = std::fs::write(&path, json!({"checked_at": now(), "details": details}).to_string());
    Ok(details)
}

struct Readiness {
    name: &'static str,
    ok: bool,
    problem: &'static str,
    fix: &'static str,
}

fn readiness(details: &Value) -> [Readiness; 4] {
    let (connection, properties) = (&details["connectionProperties"], &details["deviceProperties"]);
    [
        Readiness {
            name: "paired",
            ok: connection["pairingState"] == "paired",
            problem: "iPhone is not paired/trusted",
            fix: "unlock the iPhone, tap Trust for this Mac, or pair it in Xcode › Window › Devices and Simulators",
        },
        Readiness {
            name: "connected",
            ok: connection["tunnelState"] == "connected",
            problem: "iPhone is not connected",
            fix: "plug the iPhone in with a USB cable (or join this Mac's Wi-Fi) and unlock it",
        },
        Readiness {
            name: "developer-mode",
            ok: properties["developerModeStatus"] == "enabled",
            problem: "Developer Mode is off",
            fix: "Settings › Privacy & Security › Developer Mode on, then restart the iPhone",
        },
        Readiness {
            name: "ddi",
            ok: properties["ddiServicesAvailable"] == true,
            problem: "developer disk image is not mounted",
            fix: "open Xcode with the iPhone connected and unlocked once, so it mounts the developer disk image",
        },
    ]
}

/// A warning only: Wi-Fi works, slower.
fn wifi_note(details: &Value) -> Option<&'static str> {
    let connection = &details["connectionProperties"];
    (connection["tunnelState"] == "connected" && connection["transportType"] != "wired")
        .then_some("connected over Wi-Fi, not USB: builds and runs are slower and can drop; plug in a cable when you can")
}

fn gap(details: &Value) -> Option<String> {
    readiness(details).into_iter().find(|r| !r.ok).map(|r| format!("{}: {}", r.problem, r.fix))
}

/// Fails before anything slow when the iPhone is not ready.
pub(crate) fn preflight_device(device: &mut Device) -> Result<()> {
    let details = readiness_details(&cache(), device)
        .map_err(|e| format!("device details unavailable: keep the iPhone unlocked and connected ({e})"))?;
    if let Some(gap) = gap(&details) {
        return Err(gap);
    }
    if let Some(os) = details["deviceProperties"]["osVersionNumber"].as_str().filter(|o| !o.is_empty()) {
        device.os = os.to_owned();
    }
    device.connected = true;
    if let Some(note) = wifi_note(&details) {
        eprintln!("WARN {}: {note}", device.name);
    }
    let os = &device.os;
    device.developer_dir = Some(developer_dir_for(os).map_err(|e| {
        format!("Xcode cannot handle iOS {os}: install a matching Xcode or set FAST_DEVICE_DEVELOPER_DIR ({e})")
    })?);
    if !a_profile_lists(&device.udid) {
        return Err("no development signing profile lists this iPhone: sign in to Xcode (Settings › Accounts) \
            and run an app on this iPhone once"
            .into());
    }
    Ok(())
}

/// `anytap runner check`: what this iPhone needs before a run, each gap with its fix.
pub(super) fn check(device: &Device) -> Result<i32> {
    let (mut missing, mut fixes) = (Vec::new(), Vec::new());
    let mut gap = |name: &str, fix: &str| {
        missing.push(name.to_owned());
        fixes.push(format!("{name}: {fix}"));
    };
    let details = device_details(&device.udid).unwrap_or_else(|e| {
        gap("details", &e);
        Value::Null
    });
    let connection = &details["connectionProperties"];
    let transport = connection.get("transportType").map_or("?".into(), shown);
    println!("device={} udid={} ios={} transport={transport}", device.name, device.udid, device.os);
    if connection["tunnelState"] == "connected" {
        println!("wired={}", if transport == "wired" { "yes" } else { "no (Wi-Fi: works, slower)" });
    }
    for r in readiness(&details) {
        let state = match r.ok {
            true if r.name == "developer-mode" => "enabled",
            true => "yes",
            false => "no",
        };
        println!("{}={state}", r.name.replace('-', "_"));
        if !r.ok {
            gap(r.name, r.fix);
        }
    }
    let xcode = developer_dir_for(&device.os);
    match &xcode {
        Ok(dir) => println!("xcode={dir}"),
        Err(e) => gap("xcode", e),
    }
    let signing = pick_signing(&device.udid);
    match &signing {
        Ok(s) => println!("signing={} ({})", s.name, s.bundle_id),
        Err(e) => gap("signing", e),
    }
    if let (Ok(xcode), Ok(signing)) = (&xcode, &signing) {
        let built = cache().join(fingerprint(xcode, &signing.uuid)?).join("signed").exists();
        println!("runner={}", if built { "built" } else { "not built yet (the first run builds and signs it, 1–2 min)" });
    }
    println!("serving={}", if server::alive(&device.udid) { "yes" } else { "no" });
    println!("ui_automation=not readable: if iOS asks, Settings › Developer › Enable UI Automation");
    println!("lock=not readable: the iPhone must stay unlocked during a run (a locked one fails in seconds)");
    if missing.is_empty() {
        println!("CHECK OK");
        return Ok(0);
    }
    println!("CHECK missing: {}", missing.join(", "));
    for fix in fixes {
        println!("  {fix}");
    }
    Ok(1)
}

fn major(version: &str) -> u64 {
    version.trim().split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0)
}

/// The Xcode to run with.
pub(super) fn developer_dir_for(os: &str) -> Result<String> {
    if let Some(own) = variable("FAST_DEVICE_DEVELOPER_DIR") {
        return Ok(own);
    }
    let mut apps = files(Path::new("/Applications"));
    apps.retain(|p| file_name(p).starts_with("Xcode") && file_name(p).ends_with(".app"));
    apps.sort();
    let mut sdks = Vec::new();
    for app in apps {
        let developer = app.join("Contents/Developer").to_string_lossy().into_owned();
        let said = output(Command::new("xcrun").args(["--sdk", "iphoneos", "--show-sdk-version"]).env("DEVELOPER_DIR", &developer))?;
        if said.ok {
            sdks.push((major(&said.stdout), developer));
        }
    }
    sdks.sort();
    if sdks.is_empty() {
        return Err("no Xcode with an iphoneos SDK found in /Applications".into());
    }
    // The oldest that covers the iPhone: one newer than every SDK cannot run a test bundle.
    let known = sdks.iter().map(|(v, _)| v.to_string()).collect::<Vec<_>>().join(", ");
    let fitting = sdks.into_iter().find(|(v, _)| *v >= major(os));
    fitting.map(|(_, dir)| dir).ok_or(format!("no installed Xcode supports iOS {os}; SDKs: [{known}]"))
}

// MARK: - Signing

pub(super) struct Signing {
    profile: PathBuf,
    uuid: String,
    pub name: String,
    identity: String,
    team: String,
    pub bundle_id: String,
    entitlements: plist::Dictionary,
}

/// Hash to name.
fn signing_identities() -> Result<HashMap<String, String>> {
    let said = run(Command::new("security").args(["find-identity", "-v", "-p", "codesigning"]))?;
    let re = Regex::new(r#"\)\s+([0-9A-F]{40})\s+"([^"]+)""#).expect("a regex");
    // `-v` lists revoked certificates too.
    let lines = said.lines().filter(|l| !l.contains("CSSMERR"));
    Ok(lines.filter_map(|l| re.captures(l)).map(|c| (c[1].to_owned(), c[2].to_owned())).collect())
}

/// Xcode's provisioning profiles.
fn profiles() -> Vec<PathBuf> {
    let dirs = ["Library/Developer/Xcode/UserData/Provisioning Profiles", "Library/MobileDevice/Provisioning Profiles"];
    let all = dirs.iter().flat_map(|d| files(&home().join(d)));
    all.filter(|p| p.extension().is_some_and(|e| e == "mobileprovision")).collect()
}

/// A profile for developing on this iPhone that has not expired.
fn usable_profile(path: &Path, udid: &str) -> Option<plist::Dictionary> {
    let said = Command::new("security").args(["cms", "-D", "-i"]).arg(path).output().ok().filter(|o| o.status.success())?;
    let profile = plist::Value::from_reader_xml(&said.stdout[..]).ok()?.into_dictionary()?;
    (lists(&profile, udid) && develops(&profile) && !expired(&profile)).then_some(profile)
}

fn lists(profile: &plist::Dictionary, udid: &str) -> bool {
    let devices = profile.get("ProvisionedDevices").and_then(plist::Value::as_array);
    devices.is_some_and(|l| l.iter().any(|d| d.as_string() == Some(udid)))
}

fn develops(profile: &plist::Dictionary) -> bool {
    let entitlements = profile.get("Entitlements").and_then(plist::Value::as_dictionary);
    entitlements.and_then(|e| e.get("get-task-allow")).and_then(plist::Value::as_boolean) == Some(true)
}

fn expiry(profile: &plist::Dictionary) -> Option<SystemTime> {
    profile.get("ExpirationDate").and_then(plist::Value::as_date).map(SystemTime::from)
}

fn expired(profile: &plist::Dictionary) -> bool {
    expiry(profile).is_some_and(|e| e < SystemTime::now())
}

/// A quick look; [`pick_signing`] checks the rest.
fn a_profile_lists(udid: &str) -> bool {
    profiles().iter().any(|p| usable_profile(p, udid).is_some())
}

/// The apps on the iPhone, but not a runner of an earlier run: that one may be replaced.
fn installed_app_ids(udid: &str) -> HashSet<String> {
    let said = devicectl(&["device", "info", "apps", "--device", udid]).unwrap_or_default();
    let apps = said["result"]["apps"].as_array().into_iter().flatten();
    let real = apps.filter(|a| !a["name"].as_str().unwrap_or_default().ends_with("-Runner"));
    real.filter_map(|a| a["bundleIdentifier"].as_str().map(str::to_owned)).collect()
}

fn taken(bundle_id: &str, installed: &HashSet<String>) -> bool {
    installed.iter().any(|app| bundle_id.strip_prefix(app.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('.')))
}

/// The runner's bundle id under a profile's `application-identifier` without its team.
fn runner_id(suffix: &str) -> String {
    match suffix.strip_suffix('*') {
        Some(prefix) => format!("{prefix}fastdevice.runner"),
        None => suffix.to_owned(),
    }
}

fn digest(algorithm: &str, bytes: &[u8]) -> Result<String> {
    let mut shasum = Command::new("shasum")
        .args(["-a", algorithm])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("shasum: {e}"))?;
    let mut input = shasum.stdin.take().expect("a pipe");
    std::io::Write::write_all(&mut input, bytes).map_err(|e| format!("shasum: {e}"))?;
    drop(input);
    let out = shasum.wait_with_output().map_err(|e| format!("shasum: {e}"))?;
    let hash = String::from_utf8_lossy(&out.stdout).split_whitespace().next().unwrap_or_default().to_owned();
    if hash.is_empty() { Err("shasum failed".into()) } else { Ok(hash) }
}

pub(super) fn pick_signing(udid: &str) -> Result<Signing> {
    let identities = signing_identities()?;
    let installed = installed_app_ids(udid);
    let own = variable("FAST_DEVICE_PROFILE");
    let mut hashes: HashMap<Vec<u8>, String> = HashMap::new();
    let mut best: Option<((bool, isize, SystemTime), Signing)> = None;
    for path in profiles() {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        if own.as_ref().is_some_and(|o| *o != stem && Path::new(o) != path) {
            continue;
        }
        let Some(profile) = usable_profile(&path, udid) else { continue };
        let mut identity = None;
        for cert in profile.get("DeveloperCertificates").and_then(plist::Value::as_array).into_iter().flatten() {
            let Some(cert) = cert.as_data() else { continue };
            if !hashes.contains_key(cert) {
                hashes.insert(cert.to_vec(), digest("1", cert)?.to_uppercase());
            }
            identity = hashes.get(cert).filter(|h| identities.contains_key(*h)).cloned();
            if identity.is_some() {
                break;
            }
        }
        let Some(identity) = identity else { continue };
        let entitlements = profile.get("Entitlements").and_then(plist::Value::as_dictionary).cloned().unwrap_or_default();
        let app_id = entitlements.get("application-identifier").and_then(plist::Value::as_string).unwrap_or_default();
        let (team, suffix) = app_id.split_once('.').unwrap_or((app_id, ""));
        let bundle_id = runner_id(suffix);
        if own.is_none() && taken(&bundle_id, &installed) {
            continue;
        }
        // A wildcard first, then the fewest capabilities, then the longest-lived.
        let rank = (suffix.ends_with('*'), -(entitlements.len() as isize), expiry(&profile).unwrap_or(SystemTime::UNIX_EPOCH));
        if best.as_ref().is_some_and(|(b, _)| rank <= *b) {
            continue;
        }
        let text = |k: &str| profile.get(k).and_then(plist::Value::as_string).unwrap_or("None").to_owned();
        let (team, uuid, name) = (team.to_owned(), text("UUID"), text("Name"));
        best = Some((rank, Signing { profile: path, uuid, name, identity, team, bundle_id, entitlements }));
    }
    best.map(|(_, s)| s).ok_or_else(|| {
        format!(
            "no usable development profile for device {udid}: it must list the device, match a valid keychain \
             identity, and not reuse the bundle id of an app installed on the iPhone; \
             sign in to Xcode (Settings > Accounts) and run the app on this iPhone once, or set FAST_DEVICE_PROFILE"
        )
    })
}

// MARK: - Build

fn source() -> Result<PathBuf> {
    Ok(crate::cli::package()?.join("engines/device-runner"))
}

/// The cache folder of a build. The Python engine made the same.
fn fingerprint(developer_dir: &str, uuid: &str) -> Result<String> {
    let mut sources = below(&source()?);
    sources.retain(|p| p.is_file() && p.extension().is_some_and(|e| ["swift", "yml", "pbxproj"].iter().any(|s| e == *s)));
    sources.sort();
    let mut bytes = Vec::new();
    for path in sources {
        bytes.extend(std::fs::read(&path).map_err(|e| failed(&path, e))?);
    }
    bytes.extend(developer_dir.bytes().chain(uuid.bytes()));
    Ok(digest("256", &bytes)?[..16].to_owned())
}

/// The build's own xctestrun: `run-` and `serve-` files are copies of it for one run.
fn base_xctestrun(products: &Path) -> Result<PathBuf> {
    let mut found = files(products);
    found.retain(|p| {
        let name = file_name(p);
        name.ends_with(".xctestrun") && !name.starts_with("run-") && !name.starts_with("serve-")
    });
    found.sort();
    found.into_iter().next().ok_or(failed(products, "no xctestrun; pass --rebuild-runner"))
}

pub(super) fn build_runner(developer_dir: &str, signing: &Signing, rebuild: bool) -> Result<PathBuf> {
    let work = cache().join(fingerprint(developer_dir, &signing.uuid)?);
    let products = work.join("dd/Build/Products");
    let marker = work.join("signed");
    if marker.exists() && !rebuild {
        return base_xctestrun(&products);
    }
    std::fs::create_dir_all(&work).map_err(|e| failed(&work, e))?;
    let source = source()?;
    // The project ships; xcodegen is needed only once someone has deleted it to make it anew.
    let project = "FastDeviceRunner.xcodeproj";
    let generated = source.join(project).is_dir();
    for item in ["project.yml", "UITests", project].iter().filter(|i| **i != project || generated) {
        let (from, to) = (source.join(item), work.join(item));
        if to.is_dir() {
            std::fs::remove_dir_all(&to).map_err(|e| failed(&to, e))?;
        }
        let copied = if from.is_dir() { crate::cli::copy(&from, &to) } else { std::fs::copy(&from, &to).map(|_| ()) };
        copied.map_err(|e| failed(&from, e))?;
    }
    if !generated {
        let made = Command::new("xcodegen").arg("--version").output().is_ok();
        if !made {
            return Err("device-runner/FastDeviceRunner.xcodeproj missing and xcodegen not installed (brew install xcodegen)".into());
        }
        run(Command::new("xcodegen").args(["generate", "--quiet"]).current_dir(&work))?;
    }
    let build = output(
        Command::new("xcodebuild")
            .args(["build-for-testing", "-project", project, "-scheme", "FastDevice", "-destination", "generic/platform=iOS"])
            .arg("-derivedDataPath")
            .arg(work.join("dd"))
            .arg("CODE_SIGNING_ALLOWED=NO")
            .env("DEVELOPER_DIR", developer_dir)
            .current_dir(&work),
    )?;
    if !build.ok {
        let errors: Vec<&str> = build.stdout.lines().filter(|l| l.contains("error:")).take(5).collect();
        return Err(format!("runner build failed: {}", errors.join(" | ")));
    }
    sign_runner(&products, signing)?;
    let when = super::date(&["+%Y-%m-%dT%H:%M:%S"]);
    std::fs::write(&marker, when).map_err(|e| failed(&marker, e))?;
    base_xctestrun(&products)
}

fn sign_runner(products: &Path, signing: &Signing) -> Result<()> {
    let builds = files(products).into_iter().filter(|d| file_name(d).ends_with("-iphoneos"));
    let app = builds.flat_map(|d| files(&d)).find(|a| file_name(a).ends_with("-Runner.app"));
    let app = app.ok_or(failed(products, "the build has no runner app"))?;
    let sign = || {
        let mut command = Command::new("codesign");
        command.args(["-f", "-s", &signing.identity]);
        command
    };
    run(Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", &format!("Set CFBundleIdentifier {}", signing.bundle_id)])
        .arg(app.join("Info.plist")))?;
    std::fs::copy(&signing.profile, app.join("embedded.mobileprovision")).map_err(|e| failed(&signing.profile, e))?;
    let mut entitlements = signing.entitlements.clone();
    entitlements.insert("application-identifier".into(), format!("{}.{}", signing.team, signing.bundle_id).into());
    let path = products.join("runner.entitlements");
    plist::Value::from(entitlements).to_file_xml(&path).map_err(|e| failed(&path, e))?;
    // The innermost first.
    let mut nested = below(&app);
    nested.retain(|p| {
        p.extension().is_some_and(|e| e == "framework" || e == "dylib") && !p.to_string_lossy().contains(".dSYM")
    });
    nested.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for part in nested {
        run(sign().arg(part))?;
    }
    for bundle in files(&app.join("PlugIns")).iter().filter(|b| b.extension().is_some_and(|e| e == "xctest")) {
        run(sign().arg(bundle))?;
    }
    run(sign().arg("--entitlements").arg(&path).arg(&app))?;
    replace(&base_xctestrun(products)?, "TestHostBundleIdentifier", &signing.bundle_id)
}

/// Sets a string of the test target in an xctestrun.
pub(super) fn replace(xctestrun: &Path, key: &str, value: &str) -> Result<()> {
    let key = format!("{TEST_TARGET}.{key}");
    run(Command::new("plutil").args(["-replace", &key, "-string", value]).arg(xctestrun)).map(|_| ())
}

pub(crate) fn install_app(udid: &str, app: &str) -> Result<()> {
    run(Command::new("xcrun").args(["devicectl", "device", "install", "app", "--device", udid, app])).map(|_| ())
}

/// The screenshots and the result a one-shot run attached.
pub(super) fn export_attachments(bundle: &Path, to: &Path, developer_dir: &str) -> Result<()> {
    for developer in [Some(developer_dir), None] {
        let mut command = Command::new("xcrun");
        command.args(["xcresulttool", "export", "attachments", "--path"]).arg(bundle).arg("--output-path").arg(to);
        if let Some(dir) = developer {
            command.env("DEVELOPER_DIR", dir);
        }
        if output(&mut command)?.ok {
            break;
        }
    }
    let Ok(manifest) = std::fs::read(to.join("manifest.json")) else { return Ok(()) };
    let manifest: Value = serde_json::from_slice(&manifest).map_err(|e| failed(&to.join("manifest.json"), e))?;
    let attachments = manifest.as_array().into_iter().flatten().flat_map(|t| t["attachments"].as_array().into_iter().flatten());
    for attachment in attachments {
        let text = |k: &str| attachment[k].as_str().unwrap_or_default();
        let (file, name) = (text("exportedFileName"), attachment_name(text("suggestedHumanReadableName")));
        let name = match Path::new(file).extension() {
            Some(e) => format!("{name}.{}", e.to_string_lossy()),
            None => name,
        };
        if to.join(file).exists() {
            std::fs::rename(to.join(file), to.join(&name)).map_err(|e| failed(&to.join(name), e))?;
        }
    }
    Ok(())
}

/// `general_0_<UUID>.png` was attached as `general`.
fn attachment_name(suggested: &str) -> String {
    let stem = |s: &str| Path::new(s).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let re = Regex::new(r"_\d+_[0-9A-F-]{36}$").expect("a regex");
    stem(&re.replace(&stem(suggested), ""))
}

/// A flow's setup.preferences as launch arguments: the argument domain overrides UserDefaults for one launch and
/// is never written, so it cannot outlive the run.
pub(super) fn preference_arguments(preferences: &Map<String, Value>) -> Result<Vec<String>> {
    let mut arguments = Vec::new();
    for (key, value) in preferences {
        // Typed: a bare `YES` arrives as a String.
        let encoded = match value {
            Value::Null => {
                return Err(format!(
                    "preference '{key}': null (remove the key) works only on Simulator; on an iPhone preferences are \
                     launch arguments that can override a key but not remove it, so give the value the app reads as \
                     unset (for example 0 or \"\")"
                ));
            }
            Value::Bool(on) => if *on { "<true/>" } else { "<false/>" }.into(),
            Value::Number(n) if n.is_f64() => format!("<real>{n}</real>"),
            Value::Number(n) => format!("<integer>{n}</integer>"),
            Value::String(_) => value.to_string(),
            Value::Object(o) if o.len() == 1 && o.contains_key("$json_data") => {
                let hex: String = value["$json_data"].to_string().bytes().map(|b| format!("{b:02x}")).collect();
                format!("<{hex}>")
            }
            _ => return Err(format!("unsupported preference type for '{key}'")),
        };
        arguments.extend([format!("-{key}"), encoded]);
    }
    Ok(arguments)
}

/// The tunnel's address of an iPhone.
pub(super) fn tunnel_address(udid: &str) -> Result<String> {
    let devices = listed()?;
    let own = devices.iter().find(|d| d["hardwareProperties"]["udid"] == udid && truthy(&d["connectionProperties"]["tunnelIPAddress"]));
    let address = own.and_then(|d| d["connectionProperties"]["tunnelIPAddress"].as_str());
    address.map(str::to_owned).ok_or("no CoreDevice tunnel address; unlock the iPhone and keep it connected".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(udid: &str, name: &str, transport: &str, tunnel: &str) -> Value {
        json!({"hardwareProperties": {"udid": udid, "reality": "physical", "platform": "iOS"},
            "connectionProperties": {"pairingState": "paired", "tunnelState": tunnel, "transportType": transport},
            "deviceProperties": {"name": name, "osVersionNumber": "26.6", "developerModeStatus": "enabled",
                "ddiServicesAvailable": true}})
    }

    #[test]
    fn a_usb_iphone_is_picked_before_one_on_wi_fi() {
        let (w, u) = (device("W", "Phone W", "localNetwork", "connected"), device("U", "Phone U", "wired", "connected"));
        let x = device("X", "Phone X", "localNetwork", "connected");
        let simulator = json!({"hardwareProperties": {"udid": "S", "reality": "virtual", "platform": "iOS"}});
        let of = |l: &[&Value]| physical(&l.iter().map(|v| (*v).clone()).collect::<Vec<_>>());
        assert_eq!(pick(None, of(&[&w, &u, &simulator])).unwrap().udid, "U");
        assert_eq!(pick(Some("Phone W"), of(&[&w, &u])).unwrap().udid, "W");
        assert_eq!(pick(None, of(&[&w])).unwrap().udid, "W");
        let both = pick(None, of(&[&w, &x])).unwrap_err();
        assert_eq!(both, "pass --device: 2 connected (Wi-Fi) iPhones ['Phone W (W, iOS 26.6)', 'Phone X (X, iOS 26.6)']");
    }

    #[test]
    fn part_of_a_name_is_enough_when_one_iphone_has_it() {
        let of = |udid: &str, name: &str| physical(&[device(udid, name, "wired", "connected")]).remove(0);
        let all = || vec![of("A", "iPhone - Blue - 27"), of("B", "iPhone 16 - 26.2"), of("C", "iPhone 16 blue 18.6.2")];
        assert_eq!(pick(Some("blue - 27"), all()).unwrap().udid, "A");
        assert!(pick(Some("iPhone 16"), all()).unwrap_err().contains("matches 2 iPhones"));
        assert!(pick(Some("Green"), all()).unwrap_err().starts_with("device 'Green' not found; known: ['iPhone - Blue - 27', "));
        assert_eq!(quoted(["it's".to_owned()].into_iter()), "[\"it's\"]");
    }

    #[test]
    fn each_gap_before_a_run_has_its_fix() {
        let good = device("U", "x", "wired", "connected");
        assert_eq!((gap(&good), wifi_note(&good)), (None, None));
        for (section, key, value, message) in [
            ("connectionProperties", "pairingState", json!("unpaired"), "not paired/trusted"),
            ("connectionProperties", "tunnelState", json!("disconnected"), "not connected"),
            ("deviceProperties", "developerModeStatus", json!("disabled"), "Developer Mode is off"),
            ("deviceProperties", "ddiServicesAvailable", json!(false), "developer disk image is not mounted"),
        ] {
            let mut details = good.clone();
            details[section][key] = value;
            assert!(gap(&details).unwrap().contains(message));
        }
        assert!(wifi_note(&device("U", "x", "localNetwork", "connected")).unwrap().contains("over Wi-Fi, not USB"));
    }

    #[test]
    fn readiness_is_kept_for_a_moment() {
        let dir = std::env::temp_dir().join(format!("anytap-preflight-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kept = json!({"deviceProperties": {"osVersionNumber": "26"}});
        let listed = Device { udid: "U/1".into(), details: kept.clone(), ..Device::default() };
        readiness_details(&dir, &listed).unwrap();
        let serving = Device { udid: "U/1".into(), ..Device::default() };
        let read = readiness_details(&dir, &serving);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(read, Ok(kept));
    }

    #[test]
    fn preferences_are_typed_launch_arguments() {
        let of = |v: Value| preference_arguments(v.as_object().unwrap());
        let all = json!({"a": true, "b": 3, "c": 0.5, "d": "é\"", "e": {"$json_data": [1, "x"]}});
        assert_eq!(of(all).unwrap(), ["-a", "<true/>", "-b", "<integer>3</integer>", "-c", "<real>0.5</real>", "-d", "\"é\\\"\"", "-e",
            "<5b312c2278225d>"]);
        assert!(of(json!({"k": null})).unwrap_err().contains("only on Simulator"));
        assert!(of(json!({"k": [1]})).unwrap_err().contains("unsupported preference type for 'k'"));
    }

    #[test]
    fn a_runner_never_takes_the_id_of_an_app() {
        let installed = HashSet::from(["com.example.app".to_owned()]);
        assert!(taken("com.example.app", &installed) && taken("com.example.app.x", &installed));
        assert!(!taken("com.example.apple", &installed));
        assert_eq!((runner_id("*"), runner_id("com.x.*"), runner_id("com.x.y")),
            ("fastdevice.runner".into(), "com.x.fastdevice.runner".into(), "com.x.y".into()));
    }

    #[test]
    fn names_and_hashes() {
        assert_eq!(attachment_name("general_0_0F8FAD5B-D9CB-469F-A165-70867728950E.png"), "general");
        assert_eq!(attachment_name("zz_result.json_1_0F8FAD5B-D9CB-469F-A165-70867728950E.txt"), "zz_result");
        assert_eq!(digest("1", b"abc").unwrap(), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!((major("26.2"), major("")), (26, 0));
    }
}
