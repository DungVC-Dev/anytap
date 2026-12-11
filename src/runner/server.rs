//! The persistent runner: one xcodebuild test that stays on the iPhone and answers a JSON line with one, over
//! the CoreDevice tunnel.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use regex::Regex;
use serde_json::{Value, json};

use super::device::{Device, TEST_TARGET, build_runner, developer_dir_for, pick_signing, replace, tunnel_address};
use super::{cache, conditions, now, variable};
use crate::phone::Result;

pub(super) fn state_path(udid: &str) -> PathBuf {
    cache().join(format!("server-{udid}.json"))
}

pub(super) fn state(udid: &str) -> Option<Value> {
    read(&state_path(udid))
}

fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn port() -> u16 {
    variable("FAST_DEVICE_PORT").and_then(|p| p.parse().ok()).unwrap_or(8767)
}

pub(super) fn slowdown(udid: &str) -> f64 {
    conditions::slowdown(&conditions::load(&cache(), udid))
}

// MARK: - Requests

/// Asks the runner of an iPhone; `timeout` is in seconds.
pub(crate) fn request(udid: &str, payload: &Value, timeout: f64) -> Result<Value> {
    exchange(&state_path(udid), udid, payload, timeout)
}

fn exchange(path: &Path, udid: &str, payload: &Value, timeout: f64) -> Result<Value> {
    let state = read(path).ok_or("server not running")?;
    let log = PathBuf::from(state["log"].as_str().unwrap_or_default());
    let failure = || runtime_failure(&log_text(&log));
    let late = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock);
    let answer = match talk(&state, payload, timeout) {
        Ok(answer) => answer,
        Err(e) if late(&e) => {
            return Err(failure().unwrap_or(format!(
                "runner request timed out after {timeout:.0}s: keep the iPhone unlocked and connected, then retry"
            )));
        }
        Err(e) => return Err(format!("the runner did not answer: {e}")),
    };
    if !answer.is_empty() {
        return serde_json::from_slice(&answer).map_err(|e| format!("the runner's answer is not JSON: {e}"));
    }
    let reason = end_reason(&log);
    let failure = failure();
    // That runner is gone (it answers every request it has read), but its xcodebuild lingers over diagnostics
    // and would make the iPhone look busy. The state file goes only while it still names that runner.
    kill_runners(udid);
    if read(path).is_some_and(|s| s["pid"] == state["pid"]) {
        let _ = std::fs::remove_file(path);
    }
    let reason = if reason.is_empty() { reason } else { format!(": {reason}") };
    Err(failure.unwrap_or(format!("the runner ended without a reply{reason}; the next request starts it again")))
}

fn talk(state: &Value, payload: &Value, timeout: f64) -> std::io::Result<Vec<u8>> {
    let invalid = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, why.to_owned());
    let address: IpAddr = state["address"].as_str().unwrap_or_default().parse().map_err(|_| invalid("no address"))?;
    let port = state["port"].as_u64().and_then(|p| u16::try_from(p).ok()).ok_or(invalid("no port"))?;
    let wait = Duration::from_secs_f64(timeout.clamp(0.1, 1e6));
    let mut stream = TcpStream::connect_timeout(&SocketAddr::new(address, port), wait)?;
    stream.set_read_timeout(Some(wait))?;
    stream.set_write_timeout(Some(wait))?;
    stream.write_all(format!("{payload}\n").as_bytes())?;
    let mut answer = Vec::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        let n = match stream.read(&mut chunk) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            n => n?,
        };
        answer.extend_from_slice(&chunk[..n]);
        if n == 0 || answer.ends_with(b"\n") {
            return Ok(answer);
        }
    }
}

fn log_text(log: &Path) -> String {
    std::fs::read(log).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// The last XCTest failure in the log: a UI Automation failure (a picker value the wheel does not have) ends the
/// whole test, and the runner with it.
fn end_reason(log: &Path) -> String {
    let text = log_text(log);
    let re = Regex::new(r"(?:error:|Expected failure in)\s*-\[[^\]]*\]\s*:\s*(.+)").expect("a regex");
    let found = text.lines().rev().take(400).find_map(|l| re.captures(l));
    let said = found.map(|c| c[1].split("Reason: (").next().unwrap_or_default().trim().to_owned()).unwrap_or_default();
    said.chars().take(300).collect()
}

/// What Xcode's and XCTest's logs mean, and what to do about it. The Automation Mode, shared cache, version and
/// disconnect phrases are those in the binaries of Xcode 26.6 and 27.1; trust and passcode wording varies by iOS.
pub(super) fn runtime_failure(log: &str) -> Option<String> {
    let lower = log.to_lowercase();
    let has = |marker: &str| lower.contains(marker);
    let any = |markers: &[&str]| markers.iter().any(|m| has(m));
    let said = if has("because the device is locked") || (has("unlock ") && has(" to continue")) {
        "iPhone is locked: unlock it and run again (a longer Auto-Lock on a test phone helps)"
    } else if any(&["automation mode is not enabled", "enable ui automation", "ui automation is disabled"]) {
        "UI Automation is disabled: Enable UI Automation — Settings › Developer › Enable UI Automation"
    } else if any(&["untrusted developer", "is not trusted on this device", "profile has not been explicitly trusted",
        "certificate not trusted"])
    {
        "developer profile is not trusted: Settings › General › VPN & Device Management › trust the developer"
    } else if has("developer mode") && has("passcode") {
        "Developer Mode requires a passcode: set a device passcode, enable Developer Mode, then retry"
    } else if any(&["version of the os on the device is newer than the version of xcode",
        "device support files could not be located", "could not locate device support files"])
        || (has("xcode") && has("does not support") && has("ios"))
    {
        "iOS is newer than the selected Xcode: install a matching Xcode or set DEVELOPER_DIR"
    } else if any(&["copying shared cache", "device is busy", "preparing device support", "preparing the device"]) {
        "device is busy preparing or copying the shared cache: wait, keep it unlocked and connected; retry later"
    } else if any(&["device disconnected", "device was disconnected", "device is no longer connected",
        "lost connection to the device", "kdevicedisconnectederror"])
    {
        "iPhone disconnected mid-run: reconnect it, keep it unlocked, and retry"
    } else {
        return None;
    };
    Some(said.into())
}

/// ` since=HH:MM up=…`: a runner left on for hours keeps "Automation Running" on the iPhone.
pub(super) fn age(state: &Value, now: f64) -> String {
    let Some(started) = state["started"].as_f64() else { return String::new() };
    let minutes = ((now - started) / 60.0).floor().max(0.0) as u64;
    let up = if minutes >= 60 { format!("{}h{:02}m", minutes / 60, minutes % 60) } else { format!("{minutes}m") };
    let since = super::date(&["-r", &format!("{}", started as i64), "+%H:%M"]);
    format!(" since={since} up={up} (stop frees it, lock also locks the screen)")
}

pub(crate) fn alive(udid: &str) -> bool {
    request(udid, &json!({"op": "ping"}), 3.0 * slowdown(udid)).is_ok_and(|a| a["pong"] == true)
}

// MARK: - Start and stop

/// So that the next command finds the iPhone without devicectl.
fn remember_device(device: &Device) {
    let Some(mut state) = state(&device.udid) else { return };
    let known = device.known();
    if state.is_object() && state["device"] != known {
        state["device"] = known;
        let _ = std::fs::write(state_path(&device.udid), state.to_string());
    }
}

fn pattern(udid: &str) -> String {
    format!("serve-{udid}.xctestrun")
}

pub(crate) fn start_server(device: &Device, rebuild: bool) -> Result<()> {
    let udid = device.udid.as_str();
    if device.serving || alive(udid) {
        remember_device(device);
        return Ok(());
    }
    let holders = Command::new("pgrep").args(["-f", &pattern(udid)]).output().map_err(|e| format!("pgrep: {e}"))?;
    if holders.status.success() {
        if !left_behind(&state_path(udid), &String::from_utf8_lossy(&holders.stdout)) {
            return Err(format!(
                "{} is busy: another runner holds it (maybe another agent). Reuse it, or `anytap runner stop` only if it is yours",
                device.name
            ));
        }
        end_runner(udid);
    }
    let developer_dir = device.developer_dir.clone().map_or_else(|| developer_dir_for(&device.os), Ok)?;
    let xctestrun = build_runner(&developer_dir, &pick_signing(udid)?, rebuild)?;
    let serving = xctestrun.with_file_name(pattern(udid));
    let failed = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    std::fs::copy(&xctestrun, &serving).map_err(|e| failed(&serving, e))?;
    let port = port();
    let idle = std::env::var("FAST_DEVICE_IDLE").unwrap_or("300".into());
    replace(&serving, "TestingEnvironmentVariables.FAST_PORT", &port.to_string())?;
    replace(&serving, "TestingEnvironmentVariables.FAST_IDLE", &idle)?;
    let log = cache().join(format!("server-{udid}.log"));
    let output = std::fs::File::create(&log).map_err(|e| failed(&log, e))?;
    let errors = output.try_clone().map_err(|e| failed(&log, e))?;
    let mut xcodebuild = Command::new("xcodebuild")
        .args(["test-without-building", "-xctestrun"])
        .arg(&serving)
        .args(["-destination", &format!("id={udid}"), &format!("-only-testing:{TEST_TARGET}/FlowRunner/testServe")])
        .args(["-test-timeouts-enabled", "NO"])
        .env("DEVELOPER_DIR", &developer_dir)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        // A Ctrl-C ends this command, not the runner.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("xcodebuild: {e}"))?;
    let state = json!({
        "pid": xcodebuild.id(), "address": tunnel_address(udid)?, "port": port, "log": log,
        "started": now(), "device": device.known(),
    });
    let path = state_path(udid);
    std::fs::write(&path, state.to_string()).map_err(|e| failed(&path, e))?;
    let wait = 120.0 * slowdown(udid);
    let started = Instant::now();
    while started.elapsed().as_secs_f64() < wait {
        let text = log_text(&log);
        if let Some(failure) = runtime_failure(&text) {
            end_runner(udid);
            return Err(failure);
        }
        if let Ok(Some(_)) = xcodebuild.try_wait() {
            let lines: Vec<&str> = text.trim().lines().collect();
            let _ = std::fs::remove_file(&path);
            return Err(format!("runner exited before serving: {}", lines[lines.len().saturating_sub(6)..].join(" | ")));
        }
        if alive(udid) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    end_runner(udid);
    Err(format!("runner did not answer on port {port} within {wait:.0}s; log {}", log.display()))
}

/// Whether the process found is the runner this Mac's state file names, and started longer ago than a start can
/// take: what an idle-out leaves while xcodebuild collects diagnostics. Any other stays "busy".
fn left_behind(path: &Path, pgrep: &str) -> bool {
    let Some(pid) = read(path).and_then(|s| s["pid"].as_u64()) else { return false };
    let written = path.metadata().and_then(|m| m.modified());
    let old = written.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d.as_secs() > 130));
    old && pgrep.split_whitespace().any(|p| p == pid.to_string())
}

/// Ends a runner that never served.
pub(super) fn end_runner(udid: &str) {
    kill_runners(udid);
    let _ = std::fs::remove_file(state_path(udid));
}

pub(super) fn stop_server(udid: &str) {
    if state_path(udid).exists() {
        let _ = request(udid, &json!({"op": "stop"}), 5.0);
        release(udid);
    }
}

/// Locks the iPhone as the runner's last request, then frees it: nothing can drive it until someone types its
/// passcode.
pub(super) fn lock(device: &Device, rebuild: bool) -> Result<()> {
    start_server(device, rebuild)?;
    let answer = request(&device.udid, &json!({"op": "lock"}), 15.0);
    release(&device.udid);
    let answer = answer?;
    if answer["status"] == "pass" {
        return Ok(());
    }
    Err(answer["error"].as_str().unwrap_or("the runner did not lock the iPhone").to_owned())
}

fn release(udid: &str) {
    let _ = std::fs::remove_file(state_path(udid));
    std::thread::sleep(Duration::from_secs(1));
    kill_runners(udid);
}

/// Every one for this iPhone, also one whose state file was lost.
fn kill_runners(udid: &str) {
    let _ = Command::new("pkill").args(["-f", &pattern(udid)]).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("anytap-server-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A runner that gives each request the next of `answers`; an empty one closes the connection.
    fn runner(dir: &Path, answers: Vec<&'static str>) -> PathBuf {
        let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                std::io::BufRead::read_line(&mut std::io::BufReader::new(stream.try_clone().unwrap()), &mut line).unwrap();
                if answer == "wait" {
                    std::thread::sleep(Duration::from_millis(600));
                }
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        let log = dir.join("server.log");
        std::fs::write(&log, "").unwrap();
        let path = dir.join("server.json");
        std::fs::write(&path, json!({"pid": 1, "address": "::1", "port": port, "log": log}).to_string()).unwrap();
        path
    }

    #[test]
    fn a_request_is_answered_with_one_line() {
        let dir = Folder::new("answer");
        let path = runner(&dir.0, vec!["{\"pong\": true}\n", "wait"]);
        assert_eq!(exchange(&path, "no-such-phone", &json!({"op": "ping"}), 5.0), Ok(json!({"pong": true})));
        let late = exchange(&path, "no-such-phone", &json!({"op": "ping"}), 0.2).unwrap_err();
        assert!(late.starts_with("runner request timed out after 0s"), "{late}");
        assert!(path.exists());
        assert_eq!(exchange(&dir.0.join("none"), "no-such-phone", &json!({}), 1.0), Err("server not running".into()));
    }

    #[test]
    fn a_runner_that_ended_is_forgotten_with_its_reason() {
        let dir = Folder::new("end");
        let path = runner(&dir.0, vec![""]);
        let log = "x\nFlowRunner.swift:470: error: -[FastDeviceUITests.FlowRunner testServe] : No value 9 Reason: (more)\ny\n";
        std::fs::write(dir.0.join("server.log"), log).unwrap();
        let said = exchange(&path, "no-such-phone", &json!({"op": "action"}), 5.0).unwrap_err();
        assert_eq!(said, "the runner ended without a reply: No value 9; the next request starts it again");
        assert!(!path.exists());
    }

    #[test]
    fn a_runner_left_behind_is_one_the_state_file_names_and_old() {
        let dir = Folder::new("left");
        let path = dir.0.join("s.json");
        assert!(!left_behind(&path, "42\n"));
        std::fs::write(&path, r#"{"pid": 42}"#).unwrap();
        assert!(!left_behind(&path, "42\n"));
        let old = SystemTime::now() - Duration::from_secs(200);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        assert!(left_behind(&path, "41\n42\n") && !left_behind(&path, "421\n"));
    }

    #[test]
    fn log_failures_have_a_fix() {
        for (log, fix) in [
            ("Rejecting automation session connection because Automation Mode is not enabled", "Enable UI Automation"),
            ("Application launch failed: Untrusted Developer", "VPN & Device Management"),
            ("The device is busy: Preparing device support; Copying shared cache files", "retry later"),
            ("The version of the OS on the device is newer than the version of Xcode", "set DEVELOPER_DIR"),
            ("Developer Mode cannot be enabled because a passcode is required", "set a device passcode"),
            ("Device disconnected while trying to start test session", "disconnected mid-run"),
            ("Xcode cannot launch tests because the device is locked", "unlock it and run again"),
        ] {
            assert!(runtime_failure(log).unwrap().contains(fix), "{log}");
        }
        assert_eq!(runtime_failure("Test Suite started"), None);
    }

    #[test]
    fn a_status_says_how_long_the_runner_has_been_up() {
        assert_eq!(age(&json!({"pid": 1}), 1000.0), "");
        let of = |seconds: f64| age(&json!({"started": 1000.0}), 1000.0 + seconds);
        assert!(of(3.0 * 3600.0 + 7.0 * 60.0).contains(" up=3h07m ") && of(300.0).contains(" up=5m "));
        assert!(Regex::new(r"^ since=\d\d:\d\d ").unwrap().is_match(&of(300.0)));
    }
}
