//! One run per Simulator, and what a run changed on it: undone at its end, or by the next run.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value, json};

use super::device::{lock_dir, restore_settings, stop_stale_recorder};
use super::{preferences, proc, variable};
use crate::phone::Result;

/// A lock on a Simulator with a journal of what its run changes. A run killed outright leaves `dirty` 1, and the next
/// one repairs from the journal.
pub(crate) struct Lease {
    udid: String,
    flow: PathBuf,
    file: Option<File>,
    pub journal: Map<String, Value>,
    pub repaired: Vec<&'static str>,
}

fn open(udid: &str) -> Result<File> {
    let path = lock_dir().join(format!("{udid}.lock"));
    std::fs::create_dir_all(lock_dir())
        .and_then(|()| File::options().read(true).write(true).create(true).truncate(false).open(&path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn read(file: &mut File) -> Map<String, Value> {
    let mut text = String::new();
    let read = file.seek(SeekFrom::Start(0)).and_then(|_| file.read_to_string(&mut text));
    let journal = read.ok().and_then(|_| serde_json::from_str::<Value>(&text).ok());
    journal.and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// A session's step must not drive a Simulator a whole run holds.
pub(super) fn ensure_free(udid: &str) -> Result<()> {
    let file = open(udid)?;
    match file.try_lock() {
        Ok(()) => file.unlock().map_err(|e| e.to_string()),
        Err(_) => Err(format!("simulator busy: {udid} is running a anytap simulator flow; wait for it")),
    }
}

impl Lease {
    pub(crate) fn new(udid: &str, flow: &Path) -> Self {
        Lease { udid: udid.into(), flow: flow.into(), file: None, journal: Map::new(), repaired: Vec::new() }
    }

    /// Waits at most `wait` seconds for the run that has the Simulator.
    pub(crate) fn acquire(&mut self, wait: f64) -> Result<()> {
        let mut file = open(&self.udid)?;
        let deadline = Instant::now() + proc::span(wait);
        while file.try_lock().is_err() {
            if Instant::now() >= deadline {
                let holder = read(&mut file);
                let said = |k: &str| proc::plain(holder.get(k).unwrap_or(&Value::Null));
                let known = holder.get("pid").is_some_and(proc::truthy) && holder.get("dirty") != Some(&json!(0));
                let who = if known {
                    format!("{} (pid {}, since {})", said("flow"), said("pid"), said("started"))
                } else {
                    "another fast_ui run".into()
                };
                return Err(format!(
                    "simulator busy: {} is running {who}; wait for it, set FAST_UI_LOCK_WAIT=<seconds>, or use another simulator",
                    self.udid
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let previous = read(&mut file);
        self.file = Some(file);
        if previous.get("dirty").is_some_and(proc::truthy) {
            self.repair(&previous);
        }
        let journal = json!({
            "pid": std::process::id(), "flow": self.flow.to_string_lossy(), "started": super::run::now("+%Y-%m-%dT%H:%M:%S"), "dirty": 1,
        });
        self.journal = journal.as_object().cloned().unwrap_or_default();
        self.save();
        Ok(())
    }

    /// [`Self::acquire`], waiting as long as FAST_UI_LOCK_WAIT says.
    pub(crate) fn acquire_as_set(&mut self) -> Result<()> {
        let wait = variable("FAST_UI_LOCK_WAIT").unwrap_or_else(|| "0".into());
        self.acquire(proc::float(&json!(wait))?)
    }

    fn save(&mut self) {
        let Some(file) = &mut self.file else { return };
        let text = format!("{}\n", Value::Object(self.journal.clone()));
        let _ =
            file.set_len(0).and_then(|()| file.seek(SeekFrom::Start(0))).and_then(|_| file.write_all(text.as_bytes()));
    }

    pub(crate) fn touch(&mut self, key: &str, value: Value) {
        if self.journal.get(key) != Some(&value) {
            self.journal.insert(key.into(), value);
            self.save();
        }
    }

    /// Undoes what a killed run wrote down.
    fn repair(&mut self, previous: &Map<String, Value>) {
        let udid = self.udid.clone();
        let set = |k: &str| previous.get(k).filter(|v| proc::truthy(v));
        stop_stale_recorder(&udid);
        for (key, args) in [("status_bar", "status_bar"), ("location", "location")] {
            if set(key).is_some() {
                let _ = proc::run(&["xcrun", "simctl", args, &udid, "clear"]);
            }
        }
        if let Some(ui) = set("ui").and_then(Value::as_object) {
            restore_settings(&udid, ui);
        }
        for (service, app) in granted(previous) {
            let _ = proc::run(&["xcrun", "simctl", "privacy", &udid, "reset", &service, &app]);
        }
        if let Some(bundle) = set("bundle_id").and_then(Value::as_str) {
            let _ = proc::run(&["xcrun", "simctl", "terminate", &udid, bundle]);
            let keys: Vec<String> =
                set("preferences").and_then(Value::as_array).into_iter().flatten().map(proc::plain).collect();
            preferences::delete(&udid, bundle, &keys, previous.get("app_preferences_before"));
        }
        let all = ["status_bar", "location", "ui", "privacy", "bundle_id", "preferences"];
        self.repaired = all.into_iter().filter(|k| set(k).is_some()).collect();
        let said = |k: &str| previous.get(k).map_or("?".into(), proc::plain);
        let what = if self.repaired.is_empty() { "recorder".into() } else { self.repaired.join(", ") };
        eprintln!(
            "WARN dirty=1: previous run pid {} ({}) was killed before teardown; repaired {what}",
            said("pid"),
            said("flow")
        );
    }

    /// Lets the Simulator go; `clean`: all was undone.
    pub(crate) fn release(&mut self, clean: bool) {
        if clean && self.file.is_some() {
            self.journal.insert("dirty".into(), json!(0));
            self.save();
        }
        // Closing alone would not do: a program being started still has its copy.
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

/// The permissions a run changed, as (service, app).
fn granted(journal: &Map<String, Value>) -> Vec<(String, String)> {
    let all = journal.get("privacy").and_then(Value::as_array).into_iter().flatten();
    all.map(|p| (proc::plain(&p[0]), proc::plain(&p[1]))).collect()
}

/// Undoes what the run changed, and only that.
pub(crate) fn teardown(
    udid: &str,
    bundle: &str,
    journal: &Map<String, Value>,
    previous_ui: &[(String, String)],
    preferences: &Map<String, Value>,
    fresh_install: bool,
    keep_state: bool,
) {
    let set = |k: &str| journal.get(k).is_some_and(proc::truthy);
    let mut calls: Vec<Vec<&str>> = Vec::new();
    for what in ["status_bar", "location"] {
        if set(what) {
            calls.push(vec![what, udid, "clear"]);
        }
    }
    calls.extend(previous_ui.iter().map(|(key, value)| vec!["ui", udid, key, value]));
    let privacy = granted(journal);
    calls.extend(privacy.iter().map(|(service, app)| vec!["privacy", udid, "reset", service, app]));
    if !keep_state {
        // The next run, or a person, would start from where this one ended.
        calls.push(vec!["terminate", udid, bundle]);
    }
    let mut running: Vec<_> = calls
        .iter()
        .filter_map(|c| proc::start(&[proc::words(&["xcrun", "simctl"]), proc::words(c)].concat()))
        .collect();
    for child in &mut running {
        proc::finish(child, 60.0);
    }
    if keep_state || preferences.is_empty() {
        return;
    }
    if fresh_install {
        let _ = proc::run(&["xcrun", "simctl", "spawn", udid, "defaults", "delete", bundle]);
    } else {
        let keys: Vec<String> = preferences.keys().cloned().collect();
        preferences::delete(udid, bundle, &keys, journal.get("app_preferences_before"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_run_finds_the_simulator_busy() {
        let mut first = Lease::new("LEASE-A", Path::new("a.json"));
        first.acquire(0.0).unwrap();
        assert!(
            Lease::new("LEASE-A", Path::new("b.json")).acquire(0.0).unwrap_err().contains("is running a.json (pid ")
        );
        assert!(ensure_free("LEASE-A").unwrap_err().contains("simulator busy"));
        first.release(true);
        ensure_free("LEASE-A").unwrap();
    }

    #[test]
    fn a_killed_run_is_repaired_by_the_next() {
        proc::tests::fake(|_| Ok(proc::Output::default()));
        let mut killed = Lease::new("LEASE-B", Path::new("a.json"));
        killed.acquire(0.0).unwrap();
        killed.touch("status_bar", json!(true));
        killed.touch("bundle_id", json!("com.example.app"));
        killed.touch("preferences", json!(["seen"]));
        killed.release(false);
        let mut next = Lease::new("LEASE-B", Path::new("b.json"));
        next.acquire(0.0).unwrap();
        next.release(true);
        assert_eq!(next.repaired, ["status_bar", "bundle_id", "preferences"]);
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c.join(" ")).collect();
        for wanted in [
            "status_bar LEASE-B clear",
            "terminate LEASE-B com.example.app",
            "spawn LEASE-B defaults delete com.example.app seen",
        ] {
            assert!(calls.contains(&format!("xcrun simctl {wanted}")), "{calls:?}");
        }
    }

    #[test]
    fn only_what_changed_is_undone() {
        proc::tests::fake(|_| Ok(proc::Output::default()));
        let journal =
            json!({"location": true, "privacy": [["photos", "a.b"]], "app_preferences_before": {"seen": null}});
        let seeded = json!({"seen": true});
        let undo = |keep| {
            teardown(
                "SIM",
                "a.b",
                journal.as_object().unwrap(),
                &[("appearance".into(), "light".into())],
                seeded.as_object().unwrap(),
                false,
                keep,
            );
        };
        undo(false);
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c[2..].join(" ")).collect();
        assert_eq!(
            calls[..4],
            ["location SIM clear", "ui SIM appearance light", "privacy SIM reset photos a.b", "terminate SIM a.b"]
        );
        assert!(calls.contains(&"spawn SIM defaults delete a.b seen".to_owned()));
        proc::tests::fake(|_| Ok(proc::Output::default()));
        undo(true);
        assert_eq!(proc::tests::calls().len(), 3);
    }
}
