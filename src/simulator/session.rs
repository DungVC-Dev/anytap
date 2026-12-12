//! A flow written step by step on the live app: `start`, `do`, `labels`, `save`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value, json};

use super::device::{Variant, expanded, resolve_simulator, resolved};
use super::{REUSE, Sim, build, duo, lease, nodes, parse, preferences, proc, variable};
use crate::phone::Result;

const USAGE: &str = "usage: anytap simulator start <flow.json> [--reuse-app]
       anytap simulator do '<action json or array>' [--udid <id>] [--settle <seconds>]
       anytap simulator labels [--udid <id>] [--settle <seconds>]
       anytap simulator save [<flow.json>] [--udid <id>] [--no-verify]

A flow written step by step: `start` builds, installs and launches the app once; each `do` runs steps on it and prints
the labels after them; `save` writes the steps into the flow and runs it once.

  --udid <id>     the session of this simulator (default: the last one started)
  --reuse-app     start: skip the freshness check
  --settle <s>    do/labels: let the screen settle up to so many seconds before listing
  --no-verify     save: write the flow without running it";
/// A flow's keys in the order a person reads them.
const FIRST: [&str; 8] = ["version", "type", "name", "expect", "evidence", "app", "setup", "actions"];
/// A session's.
const SESSION: [&str; 6] = ["flow", "udid", "bundle_id", "setup", "artifacts", "actions"];
const NOT_RECORDED: [&str; 3] = ["dump", "screenshot", "labels"];

fn failed(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

/// Where the session of a Simulator, or the last one, is written down.
pub(crate) fn pointer(udid: Option<&str>) -> PathBuf {
    std::env::temp_dir().join(format!("fast-ui-session-{}", udid.unwrap_or("current")))
}

/// The session's file and what is in it.
pub(crate) fn load(udid: Option<&str>) -> Result<(PathBuf, Value)> {
    let Ok(path) = std::fs::read_to_string(pointer(udid)) else {
        return Err("no session: run `anytap simulator start <flow.json>` first".into());
    };
    let path = PathBuf::from(path.trim());
    let text = std::fs::read(&path).map_err(|e| failed(&path, e))?;
    let session = serde_json::from_slice(&text).map_err(|e| failed(&path, e))?;
    Ok((path, session))
}

/// `do` is a session's when it names one, or when one is open and no Simulator is given.
pub(super) fn takes_do(args: &[String]) -> bool {
    let given = args.iter().any(|a| a == "--simulator" || a.starts_with("--simulator="));
    if args.iter().any(|a| a == "--udid" || a.starts_with("--udid=")) {
        return true;
    }
    !given && variable("FAST_SIMULATOR").is_none() && pointer(None).exists()
}

pub(super) fn prompts(setup: &Value) -> Vec<Value> {
    setup["optional_permission_labels"].as_array().cloned().unwrap_or_default()
}

/// The preferences a flow seeds.
pub(super) fn seeds(setup: &Value) -> Map<String, Value> {
    setup["preferences"].as_object().cloned().unwrap_or_default()
}

/// Whether the app is installed afresh.
pub(super) fn fresh(setup: &Value, app: &Value) -> bool {
    let prebuilt = app.get("prebuilt").is_some_and(proc::truthy);
    setup.get("fresh_install").map_or(!prebuilt, proc::truthy)
}

/// Takes the app away with all it left, and installs it. The preferences and permissions outlive an app.
pub(super) fn reinstall(udid: &str, bundle: &str, app: &Path) -> Result<()> {
    proc::run(&["xcrun", "simctl", "uninstall", udid, bundle])?;
    proc::run(&["xcrun", "simctl", "spawn", udid, "defaults", "delete", bundle])?;
    proc::run(&["xcrun", "simctl", "privacy", udid, "reset", "all", bundle])?;
    proc::command(&["xcrun", "simctl", "install", udid, &app.to_string_lossy()]).map(|_| ())
}

fn print_screen(all: &[Value], prefix: &str) {
    println!("{prefix} labels={}", nodes::listed(&nodes::typed_labels(all, 40)));
}

/// Builds, installs and launches a flow's app; its runs go to `root`, or where they always do.
pub(crate) fn start(flow: &Path, reuse: bool, root: Option<PathBuf>) -> Result<i32> {
    let started = Instant::now();
    let flow = resolved(flow);
    let text = std::fs::read(&flow).map_err(|e| failed(&flow, e))?;
    let spec: Value = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    let base = flow.parent().unwrap_or(Path::new("/"));
    let app = build::required(&spec, "app", "flow")?;
    let setup = spec.get("setup").cloned().unwrap_or(json!({}));
    let variant = Variant::of(&setup, Variant::default())?;
    let simulator = build::required_text(app, "simulator", "app")?;
    duo::select_toolchain(&simulator, variant.pose.is_some())?;
    let udid = resolve_simulator(&simulator)?;
    let bundle = build::required_text(app, "bundle_id", "app")?;
    lease::ensure_free(&udid)?;
    let mut sim = Sim::new(&udid);
    let (app_path, built) = build::prepare(&mut sim, app, base, reuse)?;
    let prepared = started.elapsed().as_secs_f64();
    match &app_path {
        Some(path) if fresh(&setup, app) => reinstall(&udid, &bundle, path)?,
        _ => {
            proc::run(&["xcrun", "simctl", "terminate", &udid, &bundle])?;
            if let Some(path) = app_path.as_ref().filter(|_| !app.get("prebuilt").is_some_and(proc::truthy)) {
                build::install_if_changed(&udid, &bundle, path)?;
            }
        }
    }
    // A session never undoes its preferences: the app's own plist is left alone.
    preferences::set(&udid, &bundle, &seeds(&setup), true, None)?;
    if let Some(pose) = &variant.pose {
        sim.set_pose(pose, variant.orientation.as_deref())?;
    }
    let arguments: Vec<String> = setup["launch_arguments"].as_array().into_iter().flatten().map(proc::plain).collect();
    sim.launch(&bundle, &arguments, false)?;
    let launched = started.elapsed().as_secs_f64() - prepared;
    let root = root
        .or_else(|| variable("FAST_UI_ROOT").map(|r| resolved(&expanded(&r))))
        .unwrap_or_else(|| build::project_root(app, base).join("build/fast-ui"));
    let artifacts = root.join(format!("session-{udid}"));
    std::fs::create_dir_all(&artifacts).map_err(|e| failed(&artifacts, e))?;
    let path = root.join(format!("session-{udid}.json"));
    let session = json!({
        "flow": flow, "udid": udid, "bundle_id": bundle, "setup": setup, "artifacts": artifacts, "actions": [],
    });
    std::fs::write(&path, proc::pretty(&session, &SESSION) + "\n").map_err(|e| failed(&path, e))?;
    for pointer in [pointer(Some(&udid)), pointer(None)] {
        std::fs::write(&pointer, path.to_string_lossy().as_bytes()).map_err(|e| failed(&pointer, e))?;
    }
    let all = sim.wait_any(6.0, &prompts(&setup), 0.0)?;
    let phases = format!(
        r#"{{"prepare": {}, "install_launch": {}}}"#,
        json!(proc::rounded(prepared, 2)),
        json!(proc::rounded(launched, 2))
    );
    let (built, engine) = (if built { "yes" } else { "skip" }, started.elapsed().as_secs_f64());
    print_screen(&all, &format!("STARTED udid={udid} build={built} engine={engine:.2}s phases={phases}"));
    Ok(0)
}

pub(crate) fn main(args: &[String]) -> Result<i32> {
    let started = Instant::now();
    let parsed = match parse(&args[1..], USAGE, &["--udid", "--settle"], &["--reuse-app", "--no-verify"], [0, 1]) {
        Ok(parsed) => parsed,
        Err(code) => return Ok(code),
    };
    let target = parsed.words.first().map(String::as_str);
    let settle = proc::float(&json!(parsed.get("--settle").unwrap_or("0")))?;
    if args[0] == "start" {
        return start(&expanded(target.ok_or("start needs a flow path")?), parsed.has("--reuse-app"), None);
    }
    let (path, mut session) = load(parsed.get("--udid"))?;
    if args[0] == "save" {
        return save(target, &session, !parsed.has("--no-verify"), started);
    }
    let text = |key: &str| session[key].as_str().unwrap_or_default().to_owned();
    let (udid, bundle, artifacts) = (text("udid"), text("bundle_id"), PathBuf::from(text("artifacts")));
    let setup = session["setup"].clone();
    let prompts = prompts(&setup);
    lease::ensure_free(&udid)?;
    let mut sim = Sim::new(&udid);
    sim.ensure_booted()?;
    let actions = if args[0] == "labels" {
        json!([])
    } else {
        serde_json::from_str(target.unwrap_or("{}")).map_err(|e| e.to_string())?
    };
    let actions = actions.as_array().cloned().unwrap_or_else(|| vec![actions]);
    duo::check_actions(&actions)?;
    let settles = setup.get("settle_after_actions").is_some_and(proc::truthy);
    let count = |session: &Value| session["actions"].as_array().map_or(0, Vec::len);
    let mut result = None;
    for action in &actions {
        let index = count(&session) + 1;
        result = match sim.execute(action, &artifacts, index, &prompts, settles, &bundle) {
            Ok(result) => result,
            Err(e) => {
                println!("FAIL step={index} engine={:.2}s error={e}", started.elapsed().as_secs_f64());
                return Ok(1);
            }
        };
        if !NOT_RECORDED.contains(&action["type"].as_str().unwrap_or_default()) {
            if let Some(list) = session["actions"].as_array_mut() {
                list.push(action.clone());
            }
            std::fs::write(&path, proc::pretty(&session, &SESSION) + "\n").map_err(|e| failed(&path, e))?;
        }
    }
    if settle > 0.0 {
        sim.wait_settled(settle);
    }
    let all = sim.wait_any(6.0, &prompts, if settle > 0.0 { REUSE } else { 0.0 })?;
    let mut extra = String::new();
    if let Some(Value::Object(mut result)) = result.filter(proc::truthy) {
        result.remove("labels");
        extra = format!(" result={}", proc::ascii(&proc::dumps(&Value::Object(result))));
    }
    print_screen(&all, &format!("OK steps={} engine={:.2}s{extra}", count(&session), started.elapsed().as_secs_f64()));
    Ok(0)
}

/// A step as a replay needs it: run back to back, a scroll must come to rest before the next tap.
fn replayed(action: &Value) -> Value {
    let mut action = action.clone();
    if ["scroll_to", "swipe"].contains(&action["type"].as_str().unwrap_or_default()) && action.get("settle").is_none() {
        action["settle"] = json!(true);
    }
    action
}

/// Writes the session's steps into a flow, and runs it.
fn save(target: Option<&str>, session: &Value, verify: bool, started: Instant) -> Result<i32> {
    let source = PathBuf::from(session["flow"].as_str().unwrap_or_default());
    let out = target.map_or_else(|| source.clone(), |t| resolved(&expanded(t)));
    let text = std::fs::read(&source).map_err(|e| failed(&source, e))?;
    let mut spec: Value = serde_json::from_slice(&text).map_err(|e| failed(&source, e))?;
    let actions: Vec<Value> = session["actions"].as_array().into_iter().flatten().map(replayed).collect();
    let count = actions.len();
    spec["actions"] = json!(actions);
    std::fs::write(&out, proc::pretty(&spec, &FIRST) + "\n").map_err(|e| failed(&out, e))?;
    println!("SAVED {count} actions to {}", out.display());
    if !verify {
        return Ok(0);
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let ran = proc::run(&[&me.to_string_lossy(), "simulator", &out.to_string_lossy()])?;
    print!("{}", ran.out);
    eprint!("{}", ran.err);
    println!("VERIFY rc={} engine={:.2}s", ran.code, started.elapsed().as_secs_f64());
    Ok(ran.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_flow_keeps_the_rest_and_settles_its_scrolls() {
        let dir = std::env::temp_dir().join(format!("anytap-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flow = dir.join("flow.json");
        std::fs::write(
            &flow,
            json!({"version": 1, "name": "x", "app": {"simulator": "SIM"}, "actions": []}).to_string(),
        )
        .unwrap();
        let session = json!({"flow": flow, "actions": [
            {"type": "scroll_to", "label": "Row"}, {"type": "tap_label", "label": "Row"}, {"type": "swipe", "direction": "up", "settle": false},
        ]});
        assert_eq!(save(None, &session, false, Instant::now()), Ok(0));
        let text = std::fs::read_to_string(&flow).unwrap();
        let saved: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["name"], "x");
        assert_eq!(
            saved["actions"],
            json!([
                {"type": "scroll_to", "label": "Row", "settle": true}, {"type": "tap_label", "label": "Row"},
                {"type": "swipe", "direction": "up", "settle": false},
            ])
        );
        assert!(
            text.starts_with("{\n \"version\": 1,\n \"name\": \"x\",\n")
                && text.contains("  {\n   \"type\": \"scroll_to\""),
            "{text}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_step_goes_to_the_session_it_names() {
        assert!(takes_do(&proc::words(&["{}", "--udid", "A"])) && !takes_do(&proc::words(&["{}", "--simulator", "A"])));
    }

    #[test]
    fn a_prebuilt_app_is_not_installed_unless_asked() {
        assert!(fresh(&json!({}), &json!({})) && !fresh(&json!({}), &json!({"prebuilt": true})));
        assert!(
            !fresh(&json!({"fresh_install": false}), &json!({}))
                && fresh(&json!({"fresh_install": true}), &json!({"prebuilt": true}))
        );
    }
}
