//! The Simulator itself: which one, its boot, pictures, recording, settings and the app's console.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use image::RgbImage;
use serde_json::{Map, Value};

use super::{Sim, duo, proc, variable};
use crate::cli::home;
use crate::phone::Result;

/// Under Device Hub a tap is dropped when AXe exits right after it: measured on Xcode 27.0, 0 s lost every tap,
/// 0.15 s one in three, 0.25 s none.
const DEVICE_HUB_TAP_SETTLE: f64 = 0.4;
const DEVICE_HUB_WAIT: f64 = 30.0;
const STABLE_INTERVAL: f64 = 0.25;
/// Not the status bar, whose clock and icons change on their own.
const STABLE_REGION: [f64; 4] = [0.0, 0.07, 1.0, 1.0];
const RECORDER_START: f64 = 1.5;

pub(crate) const APPEARANCES: [&str; 2] = ["dark", "light"];
/// `simctl ui`'s text sizes, and what they are called in a run's name.
pub(crate) const CONTENT_SIZES: [(&str, &str); 12] = [
    ("extra-small", "xs"),
    ("small", "s"),
    ("medium", "m"),
    ("large", "l"),
    ("extra-large", "xl"),
    ("extra-extra-large", "xxl"),
    ("extra-extra-extra-large", "xxxl"),
    ("accessibility-medium", "ax-m"),
    ("accessibility-large", "ax-l"),
    ("accessibility-extra-large", "ax-xl"),
    ("accessibility-extra-extra-large", "ax-xxl"),
    ("accessibility-extra-extra-extra-large", "ax-xxxl"),
];

pub(crate) fn expanded(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if path == "~" => home(),
        None => PathBuf::from(path),
    }
}

/// The absolute path, links followed, of what may not exist yet.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    if let Ok(real) = std::fs::canonicalize(&path) {
        return real;
    }
    match (path.parent(), path.components().next_back()) {
        (Some(parent), Some(std::path::Component::ParentDir)) => {
            resolved(parent).parent().map_or_else(|| "/".into(), Path::to_owned)
        }
        (Some(parent), Some(last)) => resolved(parent).join(last),
        _ => path,
    }
}

fn runnable(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// anytap's own AXe, else the one on the PATH.
pub(super) fn axe_executable() -> String {
    let dir = variable("ANYTAP_AXE_DIR").map_or_else(|| home().join(".local/share/anytap/axe"), |d| expanded(&d));
    let own = dir.join("axe");
    if runnable(&own) { own.to_string_lossy().into_owned() } else { "axe".into() }
}

/// For CarPlay.
#[allow(dead_code)]
pub(crate) fn baguette_executable() -> String {
    if let Some(named) = variable("ANYTAP_BAGUETTE") {
        return expanded(&named).to_string_lossy().into_owned();
    }
    let dir = |name: &str, default: &str| {
        variable(name).map_or_else(|| home().join(default), |d| expanded(&d)).join("baguette")
    };
    let own = [dir("ANYTAP_BAGUETTE_DIR", ".local/share/anytap/baguette"), dir("ANYTAP_BIN_DIR", ".local/bin")];
    if let Some(found) = own.iter().find(|p| runnable(p)) {
        return resolved(found).to_string_lossy().into_owned();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).map(|d| d.join("baguette")).find(|p| runnable(p));
    found.map_or_else(|| "baguette".into(), |p| p.to_string_lossy().into_owned())
}

#[cfg(not(test))]
pub(crate) fn lock_dir() -> PathBuf {
    variable("FAST_UI_LOCK_DIR").map_or_else(|| home().join("Library/Caches/anytap/sim/locks"), PathBuf::from)
}

#[cfg(test)]
pub(crate) fn lock_dir() -> PathBuf {
    std::env::temp_dir().join(format!("anytap-locks-{}", std::process::id()))
}

// MARK: - Which

/// The Simulators `scope` ("available", "booted") names.
pub(crate) fn list_simulators(scope: &str) -> Result<Vec<Value>> {
    let args = proc::words(&["xcrun", "simctl", "list", "devices", scope, "--json"]);
    let listed = proc::checked(&args, proc::Options { timeout: Some(30.0), ..Default::default() }).map_err(|e| {
        if e.contains("timed out after") {
            "simctl list devices timed out after 30s; CoreSimulator or Device Hub is not responding".into()
        } else {
            e
        }
    })?;
    let listed: Value =
        serde_json::from_str(&listed.out).map_err(|e| format!("simctl list devices returned invalid JSON: {e}"))?;
    let groups = listed["devices"].as_object().into_iter().flat_map(Map::values);
    Ok(groups.filter_map(Value::as_array).flatten().cloned().collect())
}

pub(crate) fn field<'a>(device: &'a Value, key: &str) -> &'a str {
    device[key].as_str().unwrap_or("None")
}

/// What its folder says it is called; "" when it does not say.
pub(crate) fn simulator_name(udid: &str) -> String {
    let path = home().join("Library/Developer/CoreSimulator/Devices").join(udid).join("device.plist");
    let about = plist::Value::from_file(path).ok();
    about.as_ref().and_then(|p| p.as_dictionary()?.get("name")?.as_string()).unwrap_or_default().to_owned()
}

fn is_udid(value: &str) -> bool {
    value.len() == 36 && value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// A UDID as it is, or the one available Simulator of that name.
pub(crate) fn resolve_simulator(value: &str) -> Result<String> {
    // Short names are test doubles; a device's name has a space.
    if is_udid(value) || !value.contains(char::is_whitespace) {
        return Ok(value.into());
    }
    let mut found = list_simulators("available")?;
    found.retain(|d| d["name"] == value && d["isAvailable"] != false);
    let booted: Vec<&Value> = found.iter().filter(|d| d["state"] == "Booted").collect();
    match (&booted[..], &found[..]) {
        ([one], _) => Ok(field(one, "udid").into()),
        (_, [one]) => Ok(field(one, "udid").into()),
        (_, []) => Err(format!(
            "no available simulator named {}; run xcrun simctl list devices available",
            proc::quoted(value)
        )),
        _ => {
            let all: Vec<String> = found
                .iter()
                .map(|d| format!("{} ({}, {})", field(d, "name"), field(d, "udid"), field(d, "state")))
                .collect();
            Err(format!("simulator name {} is ambiguous: {}; use its UDID", proc::quoted(value), all.join(", ")))
        }
    }
}

/// The apps running on a booted Simulator that are not Apple's.
pub(crate) fn running_apps(udid: &str) -> Result<Vec<String>> {
    let listed = proc::run_for(&["xcrun", "simctl", "spawn", udid, "launchctl", "list"], 20.0)?;
    let re = regex::Regex::new(r"UIKitApplication:([^\[\s]+)\[").expect("a regex");
    let apps: std::collections::BTreeSet<String> =
        re.captures_iter(&listed.out).map(|c| c[1].to_owned()).filter(|a| !a.starts_with("com.apple.")).collect();
    Ok(apps.into_iter().collect())
}

/// One left behind by a killed run keeps the device busy: the next would write an empty file.
pub(crate) fn stop_stale_recorder(udid: &str) {
    let _ = proc::run(&["pkill", "-INT", "-f", &format!("simctl io {udid} recordVideo")]);
}

// MARK: - Pictures

pub(crate) fn png_size(path: &Path) -> Result<(u32, u32)> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let number = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(format!("Device Hub returned an invalid PNG: {}", path.display()));
    }
    Ok((number(16), number(20)))
}

fn picture(path: &Path) -> Result<RgbImage> {
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let reader = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|e| failed(&e))?;
    Ok(reader.decode().map_err(|e| failed(&e))?.to_rgb8())
}

/// How much of `region` (left, top, right, bottom, each 0-1) differs by `threshold` or more.
fn changed(a: &RgbImage, b: &RgbImage, region: [f64; 4], threshold: u8) -> Result<f64> {
    if a.dimensions() != b.dimensions() {
        return Err("motion frames have different dimensions".into());
    }
    let (w, h) = (a.width() as usize, a.height() as usize);
    let at = |part: f64, size: usize| (size as f64 * part).round_ties_even().clamp(0.0, size as f64) as usize;
    let (x0, y0, x1, y1) = (at(region[0], w), at(region[1], h), at(region[2], w), at(region[3], h));
    if x1 <= x0 || y1 <= y0 {
        return Err("motion region is empty".into());
    }
    let mut count = 0;
    for y in y0..y1 {
        let row = (y * w + x0) * 3..(y * w + x1) * 3;
        let (a, b) = (&a.as_raw()[row.clone()], &b.as_raw()[row]);
        if a != b {
            count += a
                .chunks_exact(3)
                .zip(b.chunks_exact(3))
                .filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) >= threshold))
                .count();
        }
    }
    Ok(count as f64 / ((x1 - x0) * (y1 - y0)) as f64)
}

pub(super) fn motion_ratio(a: &Path, b: &Path, region: [f64; 4], threshold: u8) -> Result<f64> {
    changed(&picture(a)?, &picture(b)?, region, threshold)
}

impl Sim {
    pub(crate) fn screenshot(&mut self, path: &Path, display: Option<&str>) -> Result<()> {
        let kind = match path.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
            None | Some("") => "png".to_owned(),
            Some("jpg") => "jpeg".into(),
            Some(other) => other.to_owned(),
        };
        let mut args = proc::words(&["xcrun", "simctl", "io", &self.udid, "screenshot"]);
        args.extend(self.display_option(display)?);
        args.extend([format!("--type={kind}"), path.to_string_lossy().into_owned()]);
        // It hangs for good when the Simulator dies.
        proc::checked(&args, proc::Options { timeout: Some(30.0), ..Default::default() }).map(|_| ())
    }

    /// Shoots until two pictures in a row differ by at most `ratio`: whether they did. `None`: they could not be read.
    pub(super) fn stable_screenshot(
        &mut self,
        path: &Path,
        timeout: f64,
        ratio: f64,
        display: Option<&str>,
    ) -> Result<Option<bool>> {
        self.screenshot(path, display)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let probe = path.with_file_name(format!(".probe-{name}"));
        let settled = self.settle_shots(path, &probe, timeout, ratio, display);
        let _ = std::fs::remove_file(&probe);
        settled
    }

    fn settle_shots(
        &mut self,
        path: &Path,
        probe: &Path,
        timeout: f64,
        ratio: f64,
        display: Option<&str>,
    ) -> Result<Option<bool>> {
        let deadline = Instant::now() + proc::span(timeout);
        let mut last = picture(path);
        while Instant::now() < deadline {
            proc::sleep(STABLE_INTERVAL)?;
            self.screenshot(probe, display)?;
            let next = picture(probe);
            let (Ok(a), Ok(b)) = (&last, &next) else { return Ok(None) };
            let Ok(moved) = changed(a, b, STABLE_REGION, 12) else { return Ok(None) };
            std::fs::rename(probe, path).map_err(|e| format!("{}: {e}", path.display()))?;
            if moved <= ratio {
                return Ok(Some(true));
            }
            last = next;
        }
        Ok(Some(false))
    }

    // MARK: - Boot

    pub(crate) fn ensure_booted(&mut self) -> Result<()> {
        let udid = self.udid.clone();
        // `bootstatus -b` waits for a boot under way but starts none.
        proc::run_for(&["xcrun", "simctl", "boot", &udid], 30.0)?;
        let status = proc::words(&["xcrun", "simctl", "bootstatus", &udid, "-b"]);
        proc::checked(&status, proc::Options { timeout: Some(120.0), ..Default::default() })?;
        self.ensure_device_hub()
    }

    /// Xcode 27 has Device Hub in place of Simulator.app, and AXe's automation session needs it running.
    pub(crate) fn ensure_device_hub(&mut self) -> Result<()> {
        let developer = match variable("DEVELOPER_DIR") {
            Some(dir) => dir,
            None => proc::run(&["xcode-select", "-p"])?.out.trim().to_owned(),
        };
        let hub = Path::new(&developer).parent().map(|p| p.join("Applications/DeviceHub.app"));
        let Some(hub) = hub.filter(|h| h.exists()) else { return Ok(()) };
        self.tap_settle = DEVICE_HUB_TAP_SETTLE;
        let hub = hub.to_string_lossy().into_owned();
        if proc::run(&["pgrep", "-f", &hub])?.code == 0 {
            return Ok(());
        }
        proc::command(&["open", "-g", "-a", &hub])?;
        let deadline = Instant::now() + proc::span(DEVICE_HUB_WAIT);
        while Instant::now() < deadline {
            if self.axe_any(&["describe-ui"])?.1.code == 0 {
                return Ok(());
            }
            proc::sleep(1.0)?;
        }
        Ok(())
    }

    // MARK: - Settings

    /// Takes the variant's settings; each one's old value is known before it changes.
    pub(super) fn apply_settings(&mut self, variant: &Variant) -> Result<()> {
        let wanted = [("appearance", &variant.appearance), ("content_size", &variant.content_size)];
        for (key, value) in wanted.into_iter().filter_map(|(k, v)| Some((k, v.as_deref()?))) {
            let current = proc::command(&["xcrun", "simctl", "ui", &self.udid, key])?.out.trim().to_owned();
            if current == value {
                continue;
            }
            if allowed(key).contains(&current.as_str()) {
                self.previous_ui.push((key.into(), current));
            }
            proc::command(&["xcrun", "simctl", "ui", &self.udid, key, value])?;
        }
        Ok(())
    }

    // MARK: - Console

    /// `simctl launch`; the app whose console is kept writes to its file, line by line.
    pub(super) fn launch(&self, app: &str, arguments: &[String], restart: bool) -> Result<()> {
        let mut args = proc::words(&["xcrun", "simctl", "launch"]);
        if restart {
            args.push("--terminate-running-process".into());
        }
        let mut options = proc::Options::default();
        if let Some((_, spool)) = self.app_log.as_ref().filter(|(own, _)| own == app) {
            args.extend([format!("--stdout={}", spool.display()), format!("--stderr={}", spool.display())]);
            options.env.push(("SIMCTL_CHILD_NSUnbufferedIO".into(), "YES".into()));
        }
        args.extend([self.udid.clone(), app.to_owned()]);
        args.extend_from_slice(arguments);
        proc::checked(&args, options).map(|_| ())
    }

    /// Keeps the app's console from here on. The Simulator cannot write everywhere, so it goes to the cache first.
    pub(super) fn start_app_log(&mut self, app: &str, dir: &Path) -> Result<()> {
        let spool = dir.join(format!("{}.log", self.udid));
        let failed = |e: std::io::Error| format!("{}: {e}", spool.display());
        std::fs::create_dir_all(dir).map_err(failed)?;
        // A killed run's app may still write to the old file: a new one, or else an empty one.
        if spool.exists() && std::fs::remove_file(&spool).is_err() {
            std::fs::write(&spool, "").map_err(failed)?;
        }
        self.app_log = Some((app.into(), spool));
        Ok(())
    }

    pub(super) fn keeps_log(&self) -> bool {
        self.app_log.is_some()
    }

    /// The console so far, as app.log in the run's folder: a copy, for the app goes on writing.
    pub(super) fn collect_app_log(&mut self, artifacts: &Path) -> Option<PathBuf> {
        let (_, spool) = self.app_log.take()?;
        let target = artifacts.join("app.log");
        let said = if spool.exists() { std::fs::read(&spool) } else { Ok(Vec::new()) };
        let kept = said.and_then(|bytes| std::fs::write(&target, bytes));
        let _ = std::fs::remove_file(&spool);
        match kept {
            Ok(()) => Some(target),
            Err(e) => {
                eprintln!("WARN app_log not kept: {e}");
                None
            }
        }
    }
}

pub(super) fn app_log_dir() -> PathBuf {
    variable("FAST_UI_APP_LOG_DIR").map_or_else(|| home().join("Library/Caches/anytap/sim/app-log"), PathBuf::from)
}

pub(crate) fn restore_settings(udid: &str, previous: &Map<String, Value>) {
    for (key, value) in previous {
        let _ = proc::run(&["xcrun", "simctl", "ui", udid, key, value.as_str().unwrap_or_default()]);
    }
}

pub(super) fn allowed(key: &str) -> Vec<&'static str> {
    if key == "appearance" { APPEARANCES.to_vec() } else { CONTENT_SIZES.map(|(name, _)| name).to_vec() }
}

// MARK: - Variants

/// The settings a run is made in.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Variant {
    pub appearance: Option<String>,
    pub content_size: Option<String>,
    pub pose: Option<String>,
    pub orientation: Option<String>,
}

impl Variant {
    /// What the command line says wins over `setup`.
    pub fn of(setup: &Value, cli: Variant) -> Result<Variant> {
        let text = |own: Option<String>, key: &str| {
            own.or_else(|| Some(&setup[key]).filter(|v| proc::truthy(v)).map(proc::plain))
        };
        let one_of = |key: &str, value: Option<String>, allowed: &[&str]| match value {
            Some(v) if !allowed.contains(&v.as_str()) => {
                Err(format!("unsupported {key} '{v}'; use one of {}", allowed.join(", ")))
            }
            v => Ok(v),
        };
        let pose = one_of("duo_pose", text(cli.pose, "duo_pose"), &duo::POSES)?;
        let orientation = match text(cli.orientation, "duo_orientation") {
            None => None,
            Some(wanted) => {
                let pose = pose.as_deref().ok_or("duo_orientation requires setup.duo_pose or --duo-pose")?;
                Some(duo::orientation(pose, Some(&wanted), "duo variant")?)
            }
        };
        Ok(Variant {
            appearance: one_of("appearance", text(cli.appearance, "appearance"), &["light", "dark"])?,
            content_size: one_of("content_size", text(cli.content_size, "content_size"), &allowed("content_size"))?,
            pose,
            orientation,
        })
    }

    /// The run's name: `home@dark@xxl`.
    pub fn name(&self, name: &str) -> String {
        let mut name = name.to_owned();
        if let Some(a) = &self.appearance {
            name += &format!("@{a}");
        }
        if let Some((_, short)) = CONTENT_SIZES.iter().find(|(size, _)| self.content_size.as_deref() == Some(size)) {
            name += &format!("@{short}");
        }
        if let Some(pose) = &self.pose {
            name += &format!("@duo-{pose}");
            if let Some(o) = self.orientation.as_deref().filter(|o| *o != duo::default_orientation(pose)) {
                name += &format!("-{o}");
            }
        }
        name
    }

    pub fn json(&self) -> Map<String, Value> {
        let all = [
            ("appearance", &self.appearance),
            ("content_size", &self.content_size),
            ("duo_pose", &self.pose),
            ("duo_orientation", &self.orientation),
        ];
        all.into_iter().filter_map(|(k, v)| Some((k.to_owned(), Value::from(v.as_deref()?)))).collect()
    }
}

// MARK: - Recording

/// Records the screen with `simctl io recordVideo`.
pub(super) struct Recorder {
    pub path: PathBuf,
    display: Option<String>,
    child: Option<Child>,
    pub started: Option<Instant>,
}

impl Recorder {
    pub fn new(path: PathBuf, display: Option<&str>) -> Self {
        Recorder { path, display: display.map(str::to_owned), child: None, started: None }
    }

    pub fn elapsed(&self) -> f64 {
        self.started.map_or(0.0, |s| s.elapsed().as_secs_f64())
    }

    pub fn start(&mut self, sim: &mut Sim) -> Result<()> {
        stop_stale_recorder(&sim.udid);
        let _ = std::fs::remove_file(&self.path);
        self.started = Some(Instant::now());
        let mut args = proc::words(&["xcrun", "simctl", "io", &sim.udid, "recordVideo"]);
        args.extend(sim.display_option(self.display.as_deref())?);
        args.extend(proc::words(&["--codec", "hevc", "--force", &self.path.to_string_lossy()]));
        self.child = proc::start(&args);
        proc::sleep(RECORDER_START)
    }

    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        std::thread::sleep(Duration::from_secs(1));
        let _ = std::process::Command::new("kill").args(["-INT", &child.id().to_string()]).status();
        proc::finish(&mut child, 30.0);
        let name = self.path.file_name().unwrap_or_default().to_string_lossy().into_owned() + ".sb-";
        for _ in 0..20 {
            let beside = self.path.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten();
            let partial = beside.map(|e| e.file_name()).any(|n| n.to_string_lossy().starts_with(&name));
            if self.path.exists() && !partial {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn variant(list: [Option<&str>; 4]) -> Variant {
        let [appearance, content_size, pose, orientation] = list.map(|v| v.map(str::to_owned));
        Variant { appearance, content_size, pose, orientation }
    }

    #[test]
    fn variants_name_the_run() {
        let of = |setup: Value, cli| Variant::of(&setup, variant(cli)).map(|v| v.name("home"));
        let none = [None; 4];
        let both = json!({"appearance": "light", "content_size": "large"});
        assert_eq!(of(both, [Some("dark"), Some("extra-extra-large"), None, None]).as_deref(), Ok("home@dark@xxl"));
        assert_eq!(of(json!({}), none).as_deref(), Ok("home"));
        assert_eq!(of(json!({"content_size": "accessibility-extra-large"}), none).as_deref(), Ok("home@ax-xl"));
        assert_eq!(
            of(json!({"duo_pose": "book"}), [None, None, Some("tabletop"), None]).as_deref(),
            Ok("home@duo-tabletop")
        );
        let closed = |o| json!({"duo_pose": "closed", "duo_orientation": o});
        assert_eq!(of(closed("landscape"), none).as_deref(), Ok("home@duo-closed-landscape"));
        assert_eq!(of(closed("portrait"), none).as_deref(), Ok("home@duo-closed"));
        assert!(
            of(json!({"content_size": "huge"}), none)
                .unwrap_err()
                .starts_with("unsupported content_size 'huge'; use one of extra-small")
        );
        assert!(of(json!({"duo_orientation": "landscape"}), none).unwrap_err().contains("duo_orientation requires"));
        assert!(
            of(json!({"duo_pose": "book", "duo_orientation": "portrait"}), none)
                .unwrap_err()
                .contains("book is a vertical fold")
        );
    }

    #[test]
    fn settings_are_remembered_before_they_change() {
        proc::tests::fake(|args| {
            if args.len() == 6 && args[4] == "content_size" {
                return Err("no".into());
            }
            Ok(proc::Output {
                out: if args[4] == "appearance" { "light\n" } else { "large\n" }.into(),
                ..Default::default()
            })
        });
        let mut sim = Sim::new("SIM");
        assert!(sim.apply_settings(&variant([Some("dark"), Some("small"), None, None])).is_err());
        let old = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        assert_eq!(sim.previous_ui, [old("appearance", "light"), old("content_size", "large")]);
    }

    #[test]
    fn a_name_is_one_simulator() {
        proc::tests::fake(|_| {
            let devices = json!({"devices": {"x": [
                {"name": "iPhone 17", "udid": "A", "state": "Shutdown"}, {"name": "iPhone 17", "udid": "B", "state": "Booted"},
                {"name": "iPhone 9", "udid": "C", "state": "Shutdown"}, {"name": "i Pad", "udid": "D"}, {"name": "i Pad", "udid": "E"}]}});
            Ok(proc::Output { out: devices.to_string(), ..Default::default() })
        });
        assert_eq!(resolve_simulator("SIM").as_deref(), Ok("SIM"));
        assert_eq!(resolve_simulator("iPhone 17").as_deref(), Ok("B"));
        assert_eq!(resolve_simulator("iPhone 9").as_deref(), Ok("C"));
        assert!(resolve_simulator("i Pad").unwrap_err().contains("is ambiguous: i Pad (D, None)"));
        assert_eq!(
            resolve_simulator("no one").unwrap_err(),
            "no available simulator named 'no one'; run xcrun simctl list devices available"
        );
    }

    #[test]
    fn changed_pixels_are_counted() {
        let dark = RgbImage::from_pixel(10, 10, image::Rgb([0, 0, 0]));
        let mut light = dark.clone();
        light.put_pixel(0, 9, image::Rgb([0, 200, 0]));
        light.put_pixel(0, 0, image::Rgb([200, 0, 0]));
        assert_eq!(changed(&dark, &light, [0.0, 0.0, 1.0, 1.0], 12), Ok(0.02));
        assert_eq!(changed(&dark, &light, [0.0, 0.5, 1.0, 1.0], 12), Ok(0.02));
        assert_eq!(changed(&dark, &light, [0.0, 0.0, 1.0, 1.0], 255), Ok(0.0));
        assert!(changed(&dark, &RgbImage::new(3, 3), [0.0, 0.0, 1.0, 1.0], 12).is_err());
    }

    #[test]
    fn the_console_is_kept_from_every_launch_of_the_app() {
        let dir = std::env::temp_dir().join(format!("anytap-console-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        proc::tests::fake(|_| Ok(proc::Output::default()));
        let mut sim = Sim::new("SIM");
        std::fs::write(dir.join("SIM.log"), "old").unwrap();
        sim.start_app_log("com.example.app", &dir).unwrap();
        assert!(!dir.join("SIM.log").exists());
        sim.launch("com.example.app", &["-x".into()], true).unwrap();
        sim.launch("com.example.other", &[], false).unwrap();
        let calls = proc::tests::calls();
        assert!(
            calls[0][4].starts_with("--stdout=") && calls[0].ends_with(&proc::words(&["SIM", "com.example.app", "-x"]))
        );
        assert_eq!(calls[1], proc::words(&["xcrun", "simctl", "launch", "SIM", "com.example.other"]));
        std::fs::write(dir.join("SIM.log"), "said").unwrap();
        let kept = sim.collect_app_log(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "said");
        assert!(!dir.join("SIM.log").exists() && sim.collect_app_log(&dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_path_is_resolved_also_before_it_exists() {
        assert_eq!(resolved(Path::new("/nope/a/../b")), Path::new("/nope/b"));
        assert_eq!(resolved(Path::new("/tmp/nope-x")), Path::new("/private/tmp/nope-x"));
    }
}
