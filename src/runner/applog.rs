//! The app's log: `devicectl device process launch --console` is what reliably shows an app's own `print` and
//! `os_log` lines (with OS_ACTIVITY_DT_MODE) on iOS 26; it lives as long as the app, and ending it ends the app.
//! A cursor in the state file makes `wait` and `assert` read only what came after the last match or `mark`.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regex::{Match, Regex, RegexBuilder};
use serde_json::{Value, json};

use super::{now, spaced};
use crate::phone::Result;

fn state_path(cache: &Path, udid: &str) -> PathBuf {
    cache.join(format!("applog-{udid}.json"))
}

fn stored(cache: &Path, udid: &str) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(state_path(cache, udid)).ok()?).ok()
}

/// The capture under way.
pub fn load(cache: &Path, udid: &str) -> Option<Value> {
    stored(cache, udid).filter(alive)
}

fn save(cache: &Path, udid: &str, state: &Value) -> Result<()> {
    let path = state_path(cache, udid);
    std::fs::write(&path, format!("{state}\n")).map_err(|e| format!("{}: {e}", path.display()))
}

fn pid(state: &Value) -> Option<i64> {
    state["pid"].as_i64().filter(|p| *p > 0)
}

fn kill(signal: &str, target: &str) -> bool {
    let quiet = Command::new("kill").args([signal, "--", target]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    quiet.is_ok_and(|s| s.success())
}

/// Whether the console of a capture still runs.
pub fn alive(state: &Value) -> bool {
    pid(state).is_some_and(|p| kill("-0", &p.to_string()))
}

fn launch_command(udid: &str, bundle: &str) -> Vec<String> {
    let environment = json!({"OS_ACTIVITY_DT_MODE": "YES"}).to_string();
    ["xcrun", "devicectl", "device", "process", "launch", "--device", udid, "--console", "--terminate-existing",
        "--environment-variables", &environment, bundle]
    .map(str::to_owned)
    .to_vec()
}

/// (Re)launches the app with its console going to the log file; an earlier capture ends first.
pub fn start(cache: &Path, udid: &str, bundle: &str, log: Option<&Path>) -> Result<Value> {
    start_with(cache, udid, bundle, log, &launch_command(udid, bundle))
}

fn start_with(cache: &Path, udid: &str, bundle: &str, log: Option<&Path>, command: &[String]) -> Result<Value> {
    stop(cache, udid);
    let log = log.map_or_else(|| cache.join(format!("applog-{udid}.log")), Path::to_owned);
    let failed = |e: std::io::Error| format!("{}: {e}", log.display());
    for dir in [Some(cache), log.parent()].into_iter().flatten() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let output = std::fs::File::create(&log).map_err(failed)?;
    let errors = output.try_clone().map_err(failed)?;
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{}: {e}", command[0]))?;
    let state = json!({"pid": child.id(), "bundle_id": bundle, "log": log, "cursor": 0, "started": now()});
    // So that a dead one is not taken for alive.
    std::thread::spawn(move || child.wait());
    save(cache, udid, &state)?;
    Ok(state)
}

/// Ends the capture, and with it the app; the log stays.
pub fn stop(cache: &Path, udid: &str) -> Option<Value> {
    let state = stored(cache, udid)?;
    if let Some(p) = pid(&state).filter(|_| alive(&state)) {
        let group = format!("-{p}");
        kill("-INT", &group);
        for _ in 0..30 {
            if !alive(&state) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if alive(&state) {
            kill("-KILL", &group);
        }
    }
    let _ = std::fs::remove_file(state_path(cache, udid));
    Some(state)
}

/// The log from byte `cursor` on, and where it ends.
fn text_from(state: &Value, cursor: usize) -> (String, usize) {
    let data = std::fs::read(state["log"].as_str().unwrap_or_default()).unwrap_or_default();
    (String::from_utf8_lossy(data.get(cursor..).unwrap_or_default()).into_owned(), data.len())
}

pub fn text(state: &Value) -> String {
    text_from(state, 0).0
}

fn cursor(state: &Value) -> usize {
    state["cursor"].as_u64().unwrap_or(0) as usize
}

pub fn pattern(text: &str) -> Result<Regex> {
    RegexBuilder::new(text).multi_line(true).build().map_err(|e| {
        let said = e.to_string();
        let why = said.lines().last().unwrap_or_default().trim().trim_start_matches("error: ").to_owned();
        format!("bad regex '{text}': {why}")
    })
}

fn matched_line(text: &str, found: &Match) -> String {
    let from = text[..found.start()].rfind('\n').map_or(0, |i| i + 1);
    let to = text[found.end()..].find('\n').map_or(text.len(), |i| found.end() + i);
    text[from..to].trim().to_owned()
}

/// Waits for a matching line after the cursor, and moves the cursor past it.
pub fn wait(cache: &Path, udid: &str, wanted: &str, timeout: f64) -> Result<String> {
    let mut state = require(cache, udid)?;
    let started = Instant::now();
    let re = pattern(wanted)?;
    loop {
        let (text, _) = text_from(&state, cursor(&state));
        if let Some(m) = re.find(&text) {
            state["cursor"] = json!(cursor(&state) + m.end());
            save(cache, udid, &state)?;
            return Ok(matched_line(&text, &m));
        }
        if started.elapsed().as_secs_f64() >= timeout {
            return Err(format!("no app log line matched '{wanted}' within {timeout}s{}", tail_hint(&text)));
        }
        if !alive(&state) {
            return Err(format!(
                "the app's console ended (the app quit) before a line matched '{wanted}'{}",
                tail_hint(&text)
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// `assert` (present) or `assert-absent` over the lines after the cursor: the line found.
pub fn check(cache: &Path, udid: &str, wanted: &str, present: bool) -> Result<String> {
    let state = require(cache, udid)?;
    let (text, _) = text_from(&state, cursor(&state));
    match (pattern(wanted)?.find(&text), present) {
        (None, true) => Err(format!("no app log line after the last mark matches '{wanted}'{}", tail_hint(&text))),
        (Some(m), false) => Err(format!("the app logged '{}', which matches '{wanted}'", matched_line(&text, &m))),
        (found, _) => Ok(found.map(|m| matched_line(&text, &m)).unwrap_or_default()),
    }
}

pub fn mark(cache: &Path, udid: &str) -> Result<()> {
    let mut state = require(cache, udid)?;
    state["cursor"] = json!(text_from(&state, 0).1);
    save(cache, udid, &state)
}

pub fn require(cache: &Path, udid: &str) -> Result<Value> {
    load(cache, udid).ok_or("no app log is being captured: run `anytap runner log start --app <bundle id>` first".into())
}

fn tail_hint(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    let last: Vec<&str> = lines[lines.len().saturating_sub(3)..].iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if last.is_empty() { "; nothing logged since the last mark".into() } else { format!("; last lines: {}", spaced(&json!(last))) }
}

/// What is wrong with a flow's `expect_log` and `expect_no_log` over the whole log.
pub fn check_expectations(text: &str, present: &[String], absent: &[String]) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for wanted in present {
        if !pattern(wanted)?.is_match(text) {
            problems.push(format!("expect_log '{wanted}' never matched"));
        }
    }
    for unwanted in absent {
        if let Some(m) = pattern(unwanted)?.find(text) {
            problems.push(format!("expect_no_log '{unwanted}' matched '{}'", matched_line(text, &m)));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Capture(PathBuf);

    impl Capture {
        fn new(name: &str, text: &str, pid: u32) -> Self {
            let dir = std::env::temp_dir().join(format!("anytap-applog-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("app.log"), text).unwrap();
            let state = json!({"pid": pid, "bundle_id": "com.example.app", "log": dir.join("app.log"), "cursor": 0});
            save(&dir, "U", &state).unwrap();
            Capture(dir)
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dead() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        child.id()
    }

    #[test]
    fn the_console_is_attached_and_os_log_is_mirrored() {
        let command = launch_command("U", "com.example.app");
        assert!(command.contains(&"--console".into()) && command.contains(&"--terminate-existing".into()));
        assert!(command.contains(&r#"{"OS_ACTIVITY_DT_MODE":"YES"}"#.into()));
        assert_eq!(command.last().unwrap(), "com.example.app");
    }

    #[test]
    fn a_capture_is_started_and_ended() {
        let c = Capture::new("start", "", dead());
        let state = start_with(&c.0, "U", "com.example.app", None, &["sleep".into(), "30".into()]).unwrap();
        assert_eq!(load(&c.0, "U").unwrap()["bundle_id"], "com.example.app");
        stop(&c.0, "U");
        assert!(!alive(&state) && load(&c.0, "U").is_none());
    }

    #[test]
    fn a_dead_capture_is_not_loaded() {
        let c = Capture::new("dead", "x\n", dead());
        assert!(load(&c.0, "U").is_none());
        assert!(require(&c.0, "U").unwrap_err().contains("log start"));
    }

    #[test]
    fn wait_moves_the_cursor_so_a_line_matches_once() {
        let c = Capture::new("wait", "boot\n[Player] song changed: A - B playing=true\nother\n", std::process::id());
        assert_eq!(wait(&c.0, "U", "song changed: (.+)", 1.0).unwrap(), "[Player] song changed: A - B playing=true");
        let late = wait(&c.0, "U", "song changed", 0.2).unwrap_err();
        assert!(late.ends_with(r#"within 0.2s; last lines: ["other"]"#), "{late}");
        let mut log = std::fs::OpenOptions::new().append(true).open(c.0.join("app.log")).unwrap();
        std::io::Write::write_all(&mut log, b"[Player] song changed: C - D\n").unwrap();
        assert!(wait(&c.0, "U", "song changed", 1.0).unwrap().contains("C - D"));
    }

    #[test]
    fn assert_and_assert_absent_read_after_the_mark() {
        let c = Capture::new("mark", "skip next: not_authorized\n", std::process::id());
        assert!(check(&c.0, "U", "not_authorized", true).unwrap().contains("not_authorized"));
        assert!(check(&c.0, "U", "not_authorized", false).unwrap_err().contains("matches 'not_authorized'"));
        mark(&c.0, "U").unwrap();
        assert_eq!(check(&c.0, "U", "not_authorized", false), Ok(String::new()));
        assert!(check(&c.0, "U", "not_authorized", true).unwrap_err().contains("nothing logged since the last mark"));
        assert!(check(&c.0, "U", "(", true).unwrap_err().starts_with("bad regex '(': "));
    }

    #[test]
    fn a_flow_s_expectations_are_checked() {
        let text = "song changed: A\nlyrics ready\n";
        let own = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(check_expectations(text, &own(&["song changed", "^lyrics"]), &own(&["not_authorized"])), Ok(vec![]));
        assert_eq!(
            check_expectations(text, &own(&["Failed"]), &own(&["lyrics"])),
            Ok(own(&["expect_log 'Failed' never matched", "expect_no_log 'lyrics' matched 'lyrics ready'"]))
        );
    }
}
