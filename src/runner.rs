//! `anytap runner`: flows on an iPhone through XCUITest, for what needs Xcode (recording, pinch, iOS before 27).
//! The XCUITest app is engines/device-runner.

mod applog;
mod conditions;
mod device;
mod server;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use serde_json::{Value, json};

#[allow(unused_imports)] // for `anytap carplay`
pub(crate) use device::{Device, install_app, physical_devices, preflight_device, resolve_device};
#[allow(unused_imports)]
pub(crate) use server::{alive, request, start_server};

use crate::cli::{expanded, file_name, link};
use crate::guard;
use crate::media;
use crate::phone::Result;

/// setup.content_size, as UIKit's category names it, and as `task@…` does.
const CONTENT_SIZES: [(&str, &str, &str); 12] = [
    ("extra-small", "XS", "xs"),
    ("small", "S", "s"),
    ("medium", "M", "m"),
    ("large", "L", "l"),
    ("extra-large", "XL", "xl"),
    ("extra-extra-large", "XXL", "xxl"),
    ("extra-extra-extra-large", "XXXL", "xxxl"),
    ("accessibility-medium", "AccessibilityM", "ax-m"),
    ("accessibility-large", "AccessibilityL", "ax-l"),
    ("accessibility-extra-large", "AccessibilityXL", "ax-xl"),
    ("accessibility-extra-extra-large", "AccessibilityXXL", "ax-xxl"),
    ("accessibility-extra-extra-extra-large", "AccessibilityXXXL", "ax-xxxl"),
];

// MARK: - Small things

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn cache() -> PathBuf {
    std::env::var_os("FAST_DEVICE_CACHE")
        .map_or_else(|| crate::cli::home().join("Library/Caches/anytap/runner"), PathBuf::from)
}

fn now() -> f64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn date(args: &[&str]) -> String {
    let said = Command::new("date").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    said.unwrap_or_default()
}

/// A value as the report lines show it.
fn shown(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        v => spaced(v),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// JSON on one line, with a space after each `,` and `:`.
fn spaced(v: &Value) -> String {
    match v {
        Value::Array(all) => format!("[{}]", all.iter().map(spaced).collect::<Vec<_>>().join(", ")),
        Value::Object(all) => {
            let pairs = all.iter().map(|(k, v)| format!("{}: {}", json!(k), spaced(v)));
            format!("{{{}}}", pairs.collect::<Vec<_>>().join(", "))
        }
        v => v.to_string(),
    }
}

fn failed(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

fn links(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| link(p)).collect::<Vec<_>>().join(",")
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map_or(&[], Vec::as_slice)
}

// MARK: - Arguments

const FLOW_OPTIONS: &str = "usage: anytap runner [-h] [--device DEVICE] [--install INSTALL] [--rebuild-runner] [--one-shot]
                     [--appearance {light,dark}] [--content-size SIZE] [--artifacts-root ARTIFACTS_ROOT]
                     [--record] [--session SESSION] [--before] [--app-log] [--json]
                     flow";
const FLOW_HELP: &str = "
Run a JSON UI flow on a physical iPhone via XCUITest. Subcommands: serve | stop | lock | status | check | do '<action
json>' | log start|wait|assert|assert-absent|mark|show|stop | conditions status|off.

options:
  -h, --help            show this help message and exit
  --device DEVICE       UDID or name; required when several iPhones are connected
  --install INSTALL     Install this .app on the device before the run
  --rebuild-runner      Rebuild and re-sign the cached runner
  --one-shot            Do not start the persistent runner: without one running, the flow runs through one xcodebuild
                        test (a running runner is still used)
  --appearance {light,dark}
  --content-size SIZE   extra-small, small, medium, large, extra-large, extra-extra-large, extra-extra-extra-large,
                        accessibility-medium, accessibility-large, accessibility-extra-large,
                        accessibility-extra-extra-large or accessibility-extra-extra-extra-large
  --artifacts-root ARTIFACTS_ROOT
  --record              Keep XCTest's screen recording (one-shot runs only); a PASS keeps
                        <artifacts-root>/<task>/final[-<session>].mp4 at review quality
  --session SESSION     Group this run under a session; anytap report and anytap review collate by it
  --before              This run shows the bug (e.g. on the base build): a failure at the outcome step is filed as the
                        case's before shot (env ANYTAP_EVIDENCE=0 files nothing)
  --app-log             Launch the app with its console attached and keep its log as <artifacts>/app.log; implied by the
                        flow's expect_log / expect_no_log
  --json";
const COMMAND_HELP: &str = "
options:
  -h, --help            show this help message and exit
  --device DEVICE
  --rebuild-runner";
const SERVE_HELP: &str = "
  --install INSTALL     Install this .app on the device before the runner starts";
const DO_HELP: &str = "
  --app APP             Bundle id to drive from this (or the first) action on
  --out OUT             Where screenshots and dumps go (default: a per-iPhone folder in the cache, never the project)
  --labels {all,changed,none}
                        Print every visible label (default), only labels that appeared or went away since the previous
                        do on this iPhone, or none
  --idle-wait           Use XCUITest's wait-for-idle around each event; by default it is off and the runner waits for the
                        layout to stop moving itself
  --prompt-labels PROMPT_LABELS
                        Prompt buttons this request may tap on its own: \"Allow, Don’t Allow\", or a JSON array with
                        rules such as [{\"title_contains\":\"track\",\"tap\":\"Ask App Not to Track\"}]. Without it the request
                        taps no prompt

action: One action as JSON, e.g. '{\"type\":\"tap_label\",\"label\":\"Continue\"}', or a JSON array of actions run in one
request (stops at the first failure)";
const LOG_HELP: &str = "
  --app APP             Bundle id to launch with its console (log start)
  --timeout TIMEOUT     Seconds log wait waits (default 60)
  --lines LINES         Lines log show prints (default 20)

pattern: Regex for wait / assert / assert-absent; show filters by it";
const CONDITIONS_HELP: &str = "
  --app APP             Bundle id to bring back after switching conditions off";

/// What a command takes.
struct Syntax {
    name: &'static str,
    usage: String,
    help: String,
    valued: &'static [&'static str],
    flags: &'static [&'static str],
    /// The words it takes, and whether it needs each.
    words: &'static [(&'static str, bool)],
    /// What an option's or a word's value must be one of.
    choices: Vec<(&'static str, Vec<&'static str>)>,
}

impl Syntax {
    fn flow() -> Self {
        let sizes = CONTENT_SIZES.iter().map(|(name, ..)| *name).collect();
        Syntax {
            name: "",
            usage: FLOW_OPTIONS.into(),
            help: FLOW_HELP.into(),
            valued: &["--device", "--install", "--appearance", "--content-size", "--artifacts-root", "--session"],
            flags: &["--rebuild-runner", "--serve", "--one-shot", "--record", "--before", "--app-log", "--json"],
            words: &[("flow", true)],
            choices: vec![("--appearance", vec!["light", "dark"]), ("--content-size", sizes)],
        }
    }

    fn command(name: &'static str) -> Self {
        let mut s = Syntax {
            name,
            usage: format!("usage: anytap runner {name} [-h] [--device DEVICE] [--rebuild-runner]"),
            help: COMMAND_HELP.into(),
            valued: &["--device"],
            flags: &["--rebuild-runner"],
            words: &[],
            choices: Vec::new(),
        };
        match name {
            "serve" => {
                s.usage += " [--install INSTALL]";
                s.help += SERVE_HELP;
                s.valued = &["--device", "--install"];
            }
            "log" => {
                s.usage += " [--app APP] [--timeout TIMEOUT] [--lines LINES]
                         {start,wait,assert,assert-absent,mark,show,stop} [pattern]";
                s.help += LOG_HELP;
                s.valued = &["--device", "--app", "--timeout", "--lines"];
                s.words = &[("op", true), ("pattern", false)];
                s.choices = vec![("op", vec!["start", "wait", "assert", "assert-absent", "mark", "show", "stop"])];
            }
            "conditions" => {
                s.usage += " [--app APP] {status,off}";
                s.help += CONDITIONS_HELP;
                s.valued = &["--device", "--app"];
                s.words = &[("op", true)];
                s.choices = vec![("op", vec!["status", "off"])];
            }
            "do" => {
                s.usage += " [--app APP] [--out OUT]
                        [--labels {all,changed,none}] [--idle-wait] [--prompt-labels PROMPT_LABELS]
                        action";
                s.help += DO_HELP;
                s.valued = &["--device", "--app", "--out", "--labels", "--prompt-labels"];
                s.flags = &["--rebuild-runner", "--idle-wait", "--no-idle-wait"];
                s.words = &[("action", true)];
                s.choices = vec![("--labels", vec!["all", "changed", "none"])];
            }
            _ => {}
        }
        s
    }

    fn parse(&self, args: &[String]) -> std::result::Result<Arguments, String> {
        let mut parsed = Arguments::default();
        let mut args = args.iter().peekable();
        let mut extra = Vec::new();
        let mut words = Vec::new();
        let mut only_words = false;
        let option = |a: &String| a.len() > 1 && a.starts_with('-') && !a.contains(' ') && a.parse::<f64>().is_err();
        while let Some(a) = args.next() {
            if only_words || !option(a) {
                if words.len() < self.words.len() { &mut words } else { &mut extra }.push(a.clone());
                continue;
            }
            if a == "--" {
                only_words = true;
                continue;
            }
            let (given, inline) = a.split_once('=').map_or((a.as_str(), None), |(n, v)| (n, Some(v.to_owned())));
            if given == "-h" || given == "--help" {
                parsed.help = true;
                return Ok(parsed);
            }
            let all = || self.valued.iter().chain(self.flags).copied();
            let near: Vec<&str> = all().filter(|o| *o == given).collect();
            let near = if near.is_empty() && given.len() > 2 { all().filter(|o| o.starts_with(given)).collect() } else { near };
            let name = match near[..] {
                [one] => one,
                [] => {
                    extra.push(a.clone());
                    continue;
                }
                _ => return Err(format!("ambiguous option: {given} could match {}", near.join(", "))),
            };
            if !self.valued.contains(&name) {
                if inline.is_some() {
                    return Err(format!("argument {name}: ignored explicit argument '{}'", inline.unwrap_or_default()));
                }
                parsed.flags.push(name);
                continue;
            }
            let value = inline.or_else(|| args.next_if(|v| !option(v)).cloned());
            let value = value.ok_or(format!("argument {name}: expected one argument"))?;
            self.check(name, &value)?;
            parsed.values.push((name, value));
        }
        let mut words = words.into_iter();
        for (name, needed) in self.words {
            match words.next() {
                Some(word) => {
                    self.check(name, &word)?;
                    parsed.values.push((name, word));
                }
                None if *needed => return Err(format!("the following arguments are required: {name}")),
                None => {}
            }
        }
        if extra.is_empty() { Ok(parsed) } else { Err(format!("unrecognized arguments: {}", extra.join(" "))) }
    }

    fn check(&self, name: &str, value: &str) -> std::result::Result<(), String> {
        if let Some((_, choices)) = self.choices.iter().find(|(n, _)| *n == name)
            && !choices.contains(&value)
        {
            let choices = choices.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
            return Err(format!("argument {name}: invalid choice: '{value}' (choose from {choices})"));
        }
        match name {
            "--timeout" if value.parse::<f64>().is_err() => Err(format!("argument {name}: invalid float value: '{value}'")),
            "--lines" if value.parse::<i64>().is_err() => Err(format!("argument {name}: invalid int value: '{value}'")),
            _ => Ok(()),
        }
    }

    /// The arguments, or the exit code of a usage message.
    fn read(&self, args: &[String]) -> std::result::Result<Arguments, i32> {
        let parsed = self.parse(args).and_then(|a| {
            let recording = self.name.is_empty() && a.flag("--record") && a.flag("--serve");
            if recording { Err("--record needs a one-shot run; drop --serve".into()) } else { Ok(a) }
        });
        match parsed {
            Ok(a) if a.help => {
                println!("{}\n{}", self.usage, self.help);
                Err(0)
            }
            Ok(a) => Ok(a),
            Err(e) => {
                let space = if self.name.is_empty() { "" } else { " " };
                eprintln!("{}\nanytap runner{space}{}: error: {e}", self.usage, self.name);
                Err(2)
            }
        }
    }
}

#[derive(Default, Debug)]
struct Arguments {
    values: Vec<(&'static str, String)>,
    flags: Vec<&'static str>,
    help: bool,
}

impl Arguments {
    fn get(&self, name: &str) -> Option<&str> {
        self.values.iter().rev().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }

    fn filled(&self, name: &str) -> Option<&str> {
        self.get(name).filter(|v| !v.is_empty())
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.contains(&name)
    }
}

pub fn main(args: &[String]) -> Result<i32> {
    const COMMANDS: [&str; 8] = ["serve", "stop", "lock", "status", "do", "check", "log", "conditions"];
    let name = args.first().and_then(|a| COMMANDS.into_iter().find(|c| c == a));
    let (syntax, rest) = match name {
        Some(name) => (Syntax::command(name), &args[1..]),
        None => (Syntax::flow(), args),
    };
    let a = match syntax.read(rest) {
        Ok(a) => a,
        Err(code) => return Ok(code),
    };
    match name {
        Some(name) => run_command(name, &a),
        None => run_flow(&a),
    }
}

// MARK: - Reports

/// What the runner did on its own, and what it could not.
fn notes(report: &Value) -> String {
    let mut notes = String::new();
    if report["wait_for_idle"] == "unsupported" {
        notes += " wait_for_idle=unsupported";
    }
    let taps: Vec<String> = list(report, "dismissed")
        .iter()
        .map(|d| [&d["title"], &d["tapped"]].map(|v| if v.is_null() { String::new() } else { shown(v) }).join(" → "))
        .collect();
    if !taps.is_empty() {
        notes += &format!(" dismissed={}", spaced(&json!(taps)));
    }
    let results = match list(report, "results") {
        [] if truthy(&report["result"]) => std::slice::from_ref(&report["result"]),
        all => all,
    };
    let moving: Vec<String> = results.iter().filter(|r| r["stable"] == false).map(|r| shown(&r["screenshot"])).collect();
    if !moving.is_empty() {
        notes += &format!(" unsettled={}", moving.join(","));
    }
    for r in results {
        if let (Some(from), Some(to)) = (r.get("from"), r.get("to")) {
            // wait_change reads "label|value", and most text has no value.
            let seen = [from, to].map(|v| {
                let v = shown(v);
                spaced(&json!(v.strip_suffix('|').unwrap_or(&v)))
            });
            notes += &format!(" changed={}", seen.join("→"));
        }
    }
    let skipped: Vec<String> = results.iter().filter(|r| truthy(&r["optional_missing"])).map(|r| shown(&r["step"])).collect();
    if !skipped.is_empty() {
        notes += &format!(" skipped_optional={}", skipped.join(","));
    }
    if let Some(c) = report["conditions"].as_str().filter(|c| !c.is_empty()) {
        notes += &format!(" {c}");
    }
    if let Some(log) = report["app_log"].as_str() {
        notes += &format!(" app_log={}", link(Path::new(log)));
    }
    notes
}

/// Makes the report speak of the steps the agent wrote: the results of a condition's Settings steps go, and a
/// failing step is named by the step it came from.
fn own_steps(report: &mut Value, written: &[Value], actions: &[Value], origin: &[usize]) {
    let source = |step: usize| step.checked_sub(1).and_then(|i| origin.get(i)).copied();
    let at = |v: &Value| v.as_u64().map(|n| n as usize);
    if let Some(results) = report.get_mut("results").and_then(Value::as_array_mut) {
        results.retain(|r| {
            let action = at(&r["step"]).and_then(|s| s.checked_sub(1)).and_then(|i| actions.get(i));
            !action.is_some_and(|a| truthy(&a["via"]))
        });
        for r in results {
            if let Some(own) = at(&r["step"]).and_then(source) {
                r["step"] = json!(own);
            }
        }
    }
    if report["status"] == "pass" {
        return;
    }
    let named = report["step"].as_str().and_then(|s| s.split_once('_')).and_then(|(n, _)| n.parse().ok());
    let Some(step) = named.or(at(&report["step"])) else { return };
    let Some(own) = source(step) else { return };
    let (inner, kind) = (shown(&actions[step - 1]["type"]), shown(&written[own - 1]["type"]));
    let label = if inner == kind { kind } else { format!("{kind} ({inner})") };
    if named.is_some() {
        report["step"] = json!(format!("{own:02}_{label}"));
    } else {
        report["step"] = json!(own);
        report["step_type"] = json!(label);
    }
}

/// Keeps the runner's trail for the screen map, and out of the report.
fn save_trail(report: &mut Value) {
    let trail = report.as_object_mut().and_then(|r| r.remove("trail"));
    if let Some(Value::Array(trail)) = trail.filter(truthy) {
        crate::uimap::record(&trail, "device");
    }
}

/// Moves the pictures out of an answer into a folder.
pub(crate) fn save_screenshots(answer: &mut Value, folder: &Path) -> Result<Vec<PathBuf>> {
    let shots = answer.as_object_mut().and_then(|a| a.remove("screenshots")).unwrap_or_default();
    let mut saved = Vec::new();
    for shot in shots.as_array().into_iter().flatten() {
        let name = file_name(&shown(&shot["name"]));
        let path = folder.join(if name.to_lowercase().ends_with(".png") { name } else { format!("{name}.png") });
        let png = base64::engine::general_purpose::STANDARD.decode(shot["png"].as_str().unwrap_or_default());
        let png = png.map_err(|e| format!("a screenshot came broken: {e}"))?;
        std::fs::write(&path, png).map_err(|e| failed(&path, e))?;
        saved.push(path);
    }
    Ok(saved)
}

/// Moves a dump's nodes out of a result into <name>-ui.json.
fn save_dump(result: &mut Value, folder: &Path) -> Result<Option<PathBuf>> {
    let Some(nodes) = result.as_object_mut().and_then(|r| r.remove("nodes")).filter(|n| !n.is_null()) else { return Ok(None) };
    let name = match &result["name"] {
        n if truthy(n) => file_name(&shown(n)),
        _ => format!("step-{:02}", result["step"].as_u64().unwrap_or(0)),
    };
    let path = folder.join(format!("{name}-ui.json"));
    std::fs::write(&path, format!("{nodes:#}\n")).map_err(|e| failed(&path, e))?;
    result["path"] = json!(path);
    Ok(Some(path))
}

fn save_dumps(report: &mut Value, folder: &Path) -> Result<Vec<PathBuf>> {
    let mut saved = Vec::new();
    for result in report.get_mut("results").and_then(Value::as_array_mut).into_iter().flatten() {
        saved.extend(save_dump(result, folder)?);
    }
    if let Some(result) = report.get_mut("result") {
        saved.extend(save_dump(result, folder)?);
    }
    Ok(saved)
}

/// ` labels=[…]`, or with `changed` what appeared or went away since the previous `do` on this iPhone.
fn label_report(cache: &Path, udid: &str, labels: &Value, mode: &str) -> String {
    let path = cache.join(format!("labels-{udid}.json"));
    let before: Option<Vec<Value>> = std::fs::read(&path).ok().and_then(|t| serde_json::from_slice(&t).ok());
    let empty = json!([]);
    let labels = if labels.is_array() { labels } else { &empty };
    let _ = std::fs::create_dir_all(cache);
    let _ = std::fs::write(&path, spaced(labels));
    let here = labels.as_array().expect("a list");
    match (mode, before) {
        ("none", _) => String::new(),
        ("changed", Some(before)) => {
            let added: Vec<_> = here.iter().filter(|l| !before.contains(l)).collect();
            let gone: Vec<_> = before.iter().filter(|l| !here.contains(l)).collect();
            format!(" labels_added={} labels_gone={}", spaced(&json!(added)), spaced(&json!(gone)))
        }
        _ => format!(" labels={}", spaced(labels)),
    }
}

// MARK: - Conditions

/// Seconds a request may take.
fn budget(actions: &[Value], base: f64, udid: &str) -> f64 {
    (base + conditions::seconds(actions)) * server::slowdown(udid)
}

/// Switches off what a flow or `do` left on: a note for the report, empty when nothing was.
fn restore_conditions(udid: &str, return_app: Option<&str>) -> Result<String> {
    let active = conditions::load(&cache(), udid);
    if active.is_empty() {
        return Ok(String::new());
    }
    let steps = conditions::cleanup_steps(&active, return_app);
    let said = conditions::describe(&active);
    let ask = || {
        let payload = json!({"op": "actions", "actions": steps, "wait_for_idle": false});
        let answer = request(udid, &payload, budget(&steps, 30.0, udid))?;
        if answer["status"] == "pass" { Ok(()) } else { Err(shown(&answer["error"])) }
    };
    // A slowed link can lose the runner in the middle of a request: once more, with a new one.
    let done = ask().or_else(|_: String| {
        server::end_runner(udid);
        start_server(&resolve_device(Some(udid))?, false)?;
        ask()
    });
    if let Err(problem) = done {
        return Ok(format!("conditions_left_on={said} ({problem})"));
    }
    conditions::remember(&cache(), udid, conditions::nothing())?;
    Ok(format!("conditions_restored={said}"))
}

// MARK: - App log

/// Launches the app with its console attached; returns once devicectl says it has.
fn start_app_log(udid: &str, bundle: &str, log: Option<&Path>) -> Result<Value> {
    let state = applog::start(&cache(), udid, bundle, log)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(30) {
        // Before its text: one that ends has said why.
        let ended = !applog::alive(&state);
        let text = applog::text(&state);
        if text.contains("Launched application") || text.contains("Waiting for the application to terminate") {
            break;
        }
        if ended {
            applog::stop(&cache(), udid);
            let text = text.trim();
            let tail: String = text.chars().skip(text.chars().count().saturating_sub(300)).collect();
            return Err(format!("could not launch {bundle} with its console: {tail}"));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // The app's first rows move while the rest comes in: a tap would land on another.
    std::thread::sleep(Duration::from_millis(1500));
    Ok(state)
}

fn run_log(mut device: Device, a: &Arguments) -> Result<i32> {
    let (cache, udid) = (cache(), device.udid.clone());
    let op = a.get("op").unwrap_or_default();
    let wanted = a.filled("pattern");
    if op == "start" {
        let app = a.filled("--app").ok_or("log start needs --app <bundle id>")?;
        preflight_device(&mut device)?;
        let state = start_app_log(&udid, app, None)?;
        println!("LOGGING app={app} device={} log={}", device.name, link(Path::new(state["log"].as_str().unwrap_or_default())));
        return Ok(0);
    }
    if wanted.is_none() && ["wait", "assert", "assert-absent"].contains(&op) {
        return Err(format!("log {op} needs a regex"));
    }
    let pattern = wanted.unwrap_or_default();
    let said = match op {
        "stop" => {
            let log = applog::stop(&cache, &udid).and_then(|s| s["log"].as_str().map(|l| format!(" log={}", link(Path::new(l)))));
            Ok(format!("STOPPED log device={}{}", device.name, log.unwrap_or_default()))
        }
        "mark" => applog::mark(&cache, &udid).map(|()| format!("MARKED log device={}", device.name)),
        "show" => {
            let count = a.get("--lines").and_then(|l| l.parse().ok()).unwrap_or(20);
            applog::require(&cache, &udid).and_then(|state| tail(&applog::text(&state), wanted, count))
        }
        "wait" => {
            let timeout = a.get("--timeout").and_then(|t| t.parse().ok()).unwrap_or(60.0);
            applog::wait(&cache, &udid, pattern, timeout).map(|line| format!("PASS log wait line={}", spaced(&json!(line))))
        }
        _ => applog::check(&cache, &udid, pattern, op == "assert").map(|line| {
            let line = if line.is_empty() { line } else { format!(" line={}", spaced(&json!(line))) };
            format!("PASS log {op}{line}")
        }),
    };
    match said {
        Ok(line) => {
            println!("{line}");
            Ok(0)
        }
        Err(e) => {
            eprintln!("FAIL log {op} error={e}");
            Ok(1)
        }
    }
}

/// The last lines that match; all of them for 0.
fn tail(text: &str, wanted: Option<&str>, count: i64) -> Result<String> {
    let re = wanted.map(applog::pattern).transpose()?;
    let lines: Vec<&str> = text.lines().filter(|l| re.as_ref().is_none_or(|re| re.is_match(l))).collect();
    let from = if count > 0 { lines.len().saturating_sub(count as usize) } else { (count.unsigned_abs() as usize).min(lines.len()) };
    Ok(lines[from..].join("\n"))
}

// MARK: - Commands

fn run_command(name: &str, a: &Arguments) -> Result<i32> {
    let mut written = Vec::new();
    let mut is_list = false;
    if name == "do" {
        let parsed: Value = serde_json::from_str(a.get("action").unwrap_or_default()).map_err(|e| format!("the action is not JSON: {e}"))?;
        is_list = parsed.is_array();
        written = if let Value::Array(all) = parsed { all } else { vec![parsed] };
        guard::check_actions(&written)?;
        if let Some((step, label)) = guard::risky_step(&written) {
            return Err(format!("step {step}: '{label}' looks destructive; send it alone or add \"confirm\": true"));
        }
    }
    let mut device = resolve_device(a.get("--device"))?;
    if ["serve", "lock", "do", "conditions"].contains(&name) {
        preflight_device(&mut device)?;
    }
    let udid = device.udid.clone();
    let rebuild = a.flag("--rebuild-runner");
    let conditions_on = || conditions::describe(&conditions::load(&cache(), &udid));
    match name {
        "check" => return device::check(&device),
        "log" => return run_log(device, a),
        "serve" => {
            if let Some(app) = a.filled("--install") {
                install_app(&udid, &expanded(app).to_string_lossy())?;
            }
            start_server(&device, rebuild)?;
            let state = server::state(&udid).ok_or("server not running")?;
            let [address, port, log] = ["address", "port", "log"].map(|k| shown(&state[k]));
            println!("SERVING device={} address=[{address}]:{port} log={log}", device.name);
        }
        "conditions" => {
            let on = conditions_on();
            if a.get("op") == Some("status") || conditions::load(&cache(), &udid).is_empty() {
                println!("CONDITIONS device={} {}", device.name, if on.is_empty() { "none" } else { &on });
                return Ok(0);
            }
            start_server(&device, rebuild)?;
            let note = restore_conditions(&udid, a.filled("--app"))?;
            let left = note.contains("left_on");
            println!("{} conditions device={} {note}", if left { "FAIL" } else { "PASS" }, device.name);
            return Ok(i32::from(left));
        }
        "stop" => {
            let note = if alive(&udid) { restore_conditions(&udid, None)? } else { String::new() };
            server::stop_server(&udid);
            let on = conditions_on();
            let tail = match (note.is_empty(), on.is_empty()) {
                (false, _) => format!(" {note}"),
                (true, false) => format!(" conditions_left_on={on} (run `anytap runner conditions off`)"),
                _ => String::new(),
            };
            println!("STOPPED device={}{tail}", device.name);
        }
        "lock" => {
            server::lock(&device, rebuild)?;
            println!("LOCKED device={}", device.name);
        }
        "status" => {
            let up = alive(&udid);
            let age = if up { server::state(&udid).map(|s| server::age(&s, now())).unwrap_or_default() } else { String::new() };
            println!("{} device={}{age}", if up { "SERVING" } else { "IDLE" }, device.name);
        }
        _ => {
            start_server(&device, rebuild)?;
            return run_do(&udid, a, written, is_list);
        }
    }
    Ok(0)
}

fn run_do(udid: &str, a: &Arguments, mut written: Vec<Value>, is_list: bool) -> Result<i32> {
    let logged = applog::load(&cache(), udid).and_then(|s| s["bundle_id"].as_str().map(str::to_owned));
    let app = a.filled("--app").map(str::to_owned).or(logged);
    if let (Some(app), Some(first)) = (&app, written.first_mut())
        && first.get("app").is_none()
    {
        // The app `log start` launched is not one the runner knows.
        first["app"] = json!(app);
    }
    let (actions, origin) = conditions::expand(&written, app.as_deref())?;
    let wanted = conditions::requested(&written)?;
    if !wanted.is_empty() {
        conditions::remember(&cache(), udid, wanted)?;
    }
    let timeout = budget(&actions, 30.0, udid);
    let several = is_list || actions.len() > 1;
    let payload = do_request(&actions, several, a)?;
    let mut answer = request(udid, &payload, timeout)?;
    save_trail(&mut answer);
    if several {
        own_steps(&mut answer, &written, &actions, &origin);
    }
    let out = a.filled("--out").map_or_else(|| cache().join("do").join(udid), expanded);
    std::fs::create_dir_all(&out).map_err(|e| failed(&out, e))?;
    let shots = save_screenshots(&mut answer, &out)?;
    let dumps = save_dumps(&mut answer, &out)?;
    let on = conditions::describe(&conditions::load(&cache(), udid));
    let on = if on.is_empty() { on } else { format!(" conditions_on={on}") };
    let labels = label_report(&cache(), udid, &answer["labels"], a.get("--labels").unwrap_or("all"));
    println!("{}{on}{labels}", do_line(&answer, &written, several, &shots, &dumps));
    Ok(i32::from(answer["status"] != "pass"))
}

fn do_request(actions: &[Value], several: bool, a: &Arguments) -> Result<Value> {
    let mut payload =
        if several { json!({"op": "actions", "actions": actions}) } else { json!({"op": "action", "action": actions[0]}) };
    if !a.flag("--idle-wait") {
        payload["wait_for_idle"] = json!(false);
    }
    if let Some(prompts) = a.filled("--prompt-labels") {
        payload["optional_permission_labels"] = json!(guard::parse_prompt_labels(prompts)?);
    }
    Ok(payload)
}

fn do_line(answer: &Value, written: &[Value], several: bool, shots: &[PathBuf], dumps: &[PathBuf]) -> String {
    let pass = answer["status"] == "pass";
    let mut line = String::from(if pass { "PASS" } else { "FAIL" });
    if several {
        line += &format!(" actions={}", written.len());
        if !pass && truthy(&answer["step"]) {
            let step = answer["step"].as_u64().and_then(|s| (s as usize).checked_sub(1)).and_then(|i| written.get(i));
            let kind = match &answer["step_type"] {
                k if truthy(k) => shown(k),
                _ => step.map_or("?".into(), |a| shown(&a["type"])),
            };
            line += &format!(" step={} type={kind}", shown(&answer["step"]));
        }
    } else {
        line += &format!(" {}", shown(&written[0]["type"]));
    }
    if truthy(&answer["error"]) {
        line += &format!(" error={}", shown(&answer["error"]));
    }
    if !shots.is_empty() {
        line += &format!(" screenshot{}={}", if shots.len() > 1 { "s" } else { "" }, links(shots));
    }
    if !dumps.is_empty() {
        line += &format!(" ui={}", links(dumps));
    }
    line + &notes(answer)
}

// MARK: - Flows

fn content_size(name: &str) -> Result<(&'static str, &'static str)> {
    let found = CONTENT_SIZES.iter().find(|(n, ..)| *n == name);
    let names = || CONTENT_SIZES.iter().map(|(n, ..)| format!("'{n}'")).collect::<Vec<_>>().join(", ");
    found.map(|(_, category, tag)| (*category, *tag)).ok_or_else(|| format!("unknown content size '{name}'; use one of [{}]", names()))
}

/// `task@dark@ax-l`, as Simulator runs are named.
fn variant_name(name: &str, appearance: Option<&str>, size: Option<&str>) -> Result<String> {
    let mut name = name.to_owned();
    if let Some(appearance) = appearance {
        name += &format!("@{appearance}");
    }
    if let Some(size) = size {
        name += &format!("@{}", content_size(size)?.1);
    }
    Ok(name)
}

/// The flow as the runner takes it, and the step each of its actions came from.
fn prepare_flow(spec: &Value, appearance: Option<&str>, size: Option<&str>) -> Result<(Value, Vec<usize>)> {
    let mut setup = spec["setup"].as_object().cloned().unwrap_or_default();
    if let Some(entries) = setup.get("optional_permission_labels") {
        guard::prompt_entries(entries)?;
    }
    if let Some(appearance) = appearance {
        setup.insert("appearance".into(), json!(appearance));
    }
    let own = setup.remove("content_size");
    let size = size.or(own.as_ref().and_then(Value::as_str)).filter(|s| !s.is_empty());
    let mut arguments = match setup.remove("preferences") {
        Some(Value::Object(preferences)) => device::preference_arguments(&preferences)?,
        _ => Vec::new(),
    };
    if let Some(size) = size {
        // No simctl here: UIKit reads the category from the argument domain.
        let category = format!("UICTContentSizeCategory{}", content_size(size)?.0);
        arguments.extend(["-UIPreferredContentSizeCategoryName".into(), category]);
    }
    let given = setup.get("launch_arguments").and_then(Value::as_array).into_iter().flatten().map(shown);
    arguments.extend(given.collect::<Vec<_>>());
    setup.insert("launch_arguments".into(), json!(arguments));
    let (actions, origin) = conditions::expand(list(spec, "actions"), spec["app"]["bundle_id"].as_str())?;
    let mut prepared = spec.clone();
    prepared["setup"] = Value::Object(setup);
    prepared["actions"] = Value::Array(actions);
    Ok((prepared, origin))
}

/// XCTest's recording of the run at review quality: a PASS keeps <task>/final[-<session>].mp4, a FAIL run.mp4.
fn publish_recording(artifacts: &Path, passed: bool, session: &str) -> Option<PathBuf> {
    let is_video = |p: &Path| {
        let suffix = p.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        p.is_file() && media::VIDEO_SUFFIXES.iter().any(|s| s.trim_start_matches('.') == suffix)
    };
    let all = std::fs::read_dir(artifacts).ok()?.flatten().map(|e| e.path());
    let mut recordings: Vec<PathBuf> = all.filter(|p| is_video(p)).collect();
    recordings.sort_by_key(|p| std::cmp::Reverse(p.metadata().map_or(0, |m| m.len())));
    let (primary, others) = recordings.split_first()?;
    for other in others {
        media::shrink_video(other, Some(&other.with_extension("mp4")));
    }
    let video = media::shrink_video(primary, Some(&artifacts.join("run.mp4")))?;
    media::publish_video(artifacts.parent()?, &video, passed, session)
}

/// The screenshots a run saved, in the order of its steps.
fn shot_files(actions: &[Value], artifacts: &Path, passed: bool) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for (i, action) in actions.iter().enumerate().filter(|(_, a)| a["type"] == "screenshot") {
        let name = match &action["name"] {
            n if truthy(n) => file_name(&shown(n)),
            _ => format!("step-{:02}", i + 1),
        };
        let path = [name.clone(), format!("{name}.png")].iter().map(|n| artifacts.join(n)).find(|p| p.is_file());
        found.extend(path.filter(|p| !found.contains(p)));
    }
    let failure = artifacts.join("failure.png");
    found.extend((!passed && failure.is_file() && !found.contains(&failure)).then_some(failure));
    found
}

fn run_flow(a: &Arguments) -> Result<i32> {
    let started = Instant::now();
    let path = expanded(a.get("flow").unwrap_or_default());
    let path = std::fs::canonicalize(&path).map_err(|e| failed(&path, e))?;
    let text = std::fs::read_to_string(&path).map_err(|e| failed(&path, e))?;
    let spec: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    if spec["version"] != 1 {
        return Err("flow version must be 1".into());
    }
    let (app, setup, written) = (&spec["app"], &spec["setup"], list(&spec, "actions"));
    let appearance = a.get("--appearance").or(setup["appearance"].as_str());
    let size = a.get("--content-size").or(setup["content_size"].as_str());
    let name = spec["name"].as_str().filter(|n| !n.is_empty()).map(str::to_owned);
    let name = name.unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    let name = variant_name(&name, a.get("--appearance"), a.get("--content-size"))?;
    let rebuild = a.flag("--rebuild-runner");
    let mut device = resolve_device(a.filled("--device").or(app["device"].as_str()))?;
    preflight_device(&mut device)?;
    let udid = device.udid.as_str();
    if let Some(install) = a.filled("--install").or(app["install_path"].as_str().filter(|p| !p.is_empty())) {
        install_app(udid, &expanded(install).to_string_lossy())?;
    }
    // A flow takes 4–6 s through the persistent runner, 14–20 s without; a recording needs one without.
    let record = a.flag("--record");
    if !record && !a.flag("--one-shot") {
        start_server(&device, rebuild)?;
    }
    if record && alive(udid) {
        return Err(format!(
            "--record needs a one-shot run, but a persistent runner holds {}; stop it (`anytap runner stop`) if it is yours, then rerun",
            device.name
        ));
    }

    let project = app["project_root"].as_str().map_or_else(|| path.parent().unwrap_or(Path::new("/")).to_owned(), expanded);
    let own_root = a.filled("--artifacts-root").map(str::to_owned).or_else(|| variable("FAST_DEVICE_ROOT"));
    let root = own_root.as_deref().map_or_else(|| project.join("build/fast-device"), expanded);
    let root = std::path::absolute(&root).map_err(|e| failed(&root, e))?;
    let short: String = udid.chars().take(8).collect();
    let artifacts = root.join(file_name(&name)).join(format!("{}-{short}", date(&["+%Y%m%d-%H%M%S"])));
    let keep = variable("FAST_UI_KEEP_DAYS").and_then(|d| d.parse().ok()).unwrap_or(3.0);
    media::prune_artifacts(&root, keep);
    std::fs::create_dir_all(&artifacts).map_err(|e| failed(&artifacts, e))?;
    let (mut prepared, origin) = prepare_flow(&spec, appearance, size)?;
    let actions = list(&prepared, "actions").to_vec();
    let bundle = app["bundle_id"].as_str().filter(|b| !b.is_empty());
    let wanted = conditions::requested(written)?;
    if wanted.values().any(truthy) {
        // Before the run, so that one that dies can be undone.
        conditions::remember(&cache(), udid, wanted)?;
    }
    let patterns = |key: &str| list(&spec, key).iter().map(shown).collect::<Vec<_>>();
    let (expect_log, expect_no_log) = (patterns("expect_log"), patterns("expect_no_log"));
    let mut app_log = None;
    if a.flag("--app-log") || !expect_log.is_empty() || !expect_no_log.is_empty() {
        let bundle = bundle.ok_or("--app-log needs app.bundle_id in the flow")?;
        let log = artifacts.join("app.log");
        start_app_log(udid, bundle, Some(&log))?;
        // The app under its console is the one to drive: a relaunch would end it.
        prepared["setup"]["launch"] = json!(false);
        app_log = Some(log);
    }

    let mode = if alive(udid) { "server" } else { "one-shot" };
    let ran = if mode == "server" {
        let payload = json!({"op": "flow", "flow": prepared});
        request(udid, &payload, budget(&actions, 60.0, udid)).and_then(|mut report| {
            report["screenshots"] = json!(save_screenshots(&mut report, &artifacts)?);
            Ok(report)
        })
    } else {
        run_one_shot(&device, &prepared, &artifacts, rebuild, record)
    };
    if app_log.is_some() {
        applog::stop(&cache(), udid);
    }
    let mut report = ran?;
    own_steps(&mut report, written, &actions, &origin);
    if let Some(log) = &app_log {
        report["app_log"] = json!(log);
        let text = std::fs::read(log).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let problems = applog::check_expectations(&text, &expect_log, &expect_no_log)?;
        if !problems.is_empty() && report["status"] == "pass" {
            report["status"] = json!("fail");
            report["step"] = json!("expect_log");
            report["error"] = json!(problems.join("; "));
        }
    }
    if !conditions::load(&cache(), udid).is_empty() && !truthy(&prepared["setup"]["keep_conditions"]) {
        if !alive(udid) {
            start_server(&Device { serving: false, ..device.clone() }, rebuild)?;
        }
        report["conditions"] = json!(restore_conditions(udid, bundle)?);
    }
    save_trail(&mut report);
    save_dumps(&mut report, &artifacts)?;
    let pass = report["status"] == "pass";
    let session = a.get("--session").map(str::to_owned).or_else(|| variable("FAST_UI_SESSION")).unwrap_or_default();
    let mut video = publish_recording(&artifacts, pass, &session);

    let seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    for (key, value) in [
        ("task", json!(name)),
        ("device", json!(device.name)),
        ("udid", json!(udid)),
        ("ios", json!(device.os)),
        ("mode", json!(mode)),
        ("session", json!(session)),
        ("total_seconds", json!(seconds)),
        ("artifacts", json!(artifacts)),
    ] {
        report[key] = value;
    }
    if truthy(&spec["expect"]) {
        report["expect"] = spec["expect"].clone();
    }
    if let Some(video) = &video {
        report["video"] = json!(video);
    }
    let metrics = artifacts.join("metrics.json");
    let write = |report: &Value| std::fs::write(&metrics, format!("{report:#}\n")).map_err(|e| failed(&metrics, e));
    write(&report)?;
    let shots = shot_files(written, &artifacts, pass);
    let step = report["step"].as_str().unwrap_or_default().to_owned();
    let run = crate::evidence::Run {
        spec: &spec, root: &project, task: &name, device: &device.name, before: a.flag("--before"), passed: pass, step: &step,
        shots: &shots, video: video.as_deref(),
    };
    let filed = crate::evidence::file(&run).and_then(|filed| {
        let Some(filed) = filed else { return Ok(String::new()) };
        report["evidence"] = json!(filed.dir);
        report["evidence_shots"] = json!(filed.shots);
        // A run in a folder the caller chose is copied from, never emptied.
        let emptied = pass && own_root.is_none();
        let recorded = video.clone();
        if emptied {
            video = filed.clip;
            match &video {
                Some(clip) => report["video"] = json!(clip),
                None => drop(report.as_object_mut().and_then(|r| r.remove("video"))),
            }
        }
        write(&report)?;
        if emptied {
            crate::evidence::empty_run(&artifacts, recorded.as_deref())?;
        }
        Ok(format!(" evidence={}", link(&filed.dir)))
    });
    let filed = filed.unwrap_or_else(|e| {
        report["evidence_error"] = json!(e);
        format!(" evidence_error={e}")
    });
    let watched = video.map(|v| format!(" video={}", link(&v))).unwrap_or_default();
    let tail = format!("artifacts={}{filed}", link(&artifacts));
    if a.flag("--json") {
        println!("{report:#}");
    } else if pass {
        let labels = list(&report, "results").iter().rev().find_map(|r| r.get("labels"));
        let labels = labels.map(|l| format!(" labels={}", spaced(l))).unwrap_or_default();
        println!("PASS task={name} device={} mode={mode} total={seconds:.1}s{labels}{watched}{} {tail}", device.name, notes(&report));
    } else {
        eprintln!(
            "FAIL task={name} device={} mode={mode} step={} error={}{watched}{} {tail}",
            device.name,
            shown(&report["step"]),
            shown(&report["error"]),
            notes(&report)
        );
    }
    Ok(i32::from(!pass))
}

/// The flow through one xcodebuild test of its own.
fn run_one_shot(device: &Device, prepared: &Value, artifacts: &Path, rebuild: bool, record: bool) -> Result<Value> {
    let developer_dir = device.developer_dir.clone().map_or_else(|| device::developer_dir_for(&device.os), Ok)?;
    let signing = device::pick_signing(&device.udid)?;
    let xctestrun = device::build_runner(&developer_dir, &signing, rebuild)?;
    // Beside the build: an xctestrun finds __TESTROOT__ from its own folder.
    let own = xctestrun.with_file_name(format!("run-{}.xctestrun", std::process::id()));
    std::fs::copy(&xctestrun, &own).map_err(|e| failed(&own, e))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(prepared.to_string());
    device::replace(&own, "TestingEnvironmentVariables.FAST_FLOW", &encoded)?;
    if record {
        // XCTest records every UI test, and by default drops the recording of one that passes.
        device::replace(&own, "PreferredScreenCaptureFormat", "screenRecording")?;
        device::replace(&own, "SystemAttachmentLifetime", "keepAlways")?;
    }
    let bundle = artifacts.join("result.xcresult");
    let test = device::output(
        Command::new("xcodebuild")
            .args(["test-without-building", "-xctestrun"])
            .arg(&own)
            .args(["-destination", &format!("id={}", device.udid)])
            .arg(format!("-only-testing:{}/FlowRunner/testFlow", device::TEST_TARGET))
            .arg("-resultBundlePath")
            .arg(&bundle)
            .env("DEVELOPER_DIR", &developer_dir),
    );
    let _ = std::fs::remove_file(&own);
    let test = test?;
    let log = test.stdout + &test.stderr;
    let log_file = artifacts.join("xcodebuild.log");
    std::fs::write(&log_file, &log).map_err(|e| failed(&log_file, e))?;
    if let Some(failure) = server::runtime_failure(&log) {
        return Err(failure);
    }
    device::export_attachments(&bundle, artifacts, &developer_dir)?;
    let mut kept = std::fs::read_dir(artifacts).into_iter().flatten().flatten().map(|e| e.path());
    let result = kept.find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("zz_result.")));
    let mut report = match result {
        Some(path) => {
            let text = std::fs::read(&path).map_err(|e| failed(&path, e))?;
            serde_json::from_slice::<Value>(&text).map_err(|e| failed(&path, e))?
        }
        None => {
            let errors: Vec<&str> = log.lines().filter(|l| l.to_lowercase().contains("error")).map(str::trim).take(4).collect();
            let error = if errors.is_empty() { "runner produced no result".into() } else { errors.join(" | ") };
            json!({"status": "fail", "step": "runner", "error": error})
        }
    };
    report["signing"] = json!(format!("{} ({})", signing.name, signing.bundle_id));
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("anytap-runner-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn parse(s: Syntax, args: &[&str]) -> std::result::Result<Arguments, String> {
        s.parse(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn arguments_are_read_as_meant() {
        let a = parse(Syntax::flow(), &["a.json", "--session=s", "--rec", "--device", "X Y"]).unwrap();
        assert_eq!((a.get("flow"), a.get("--session"), a.get("--device")), (Some("a.json"), Some("s"), Some("X Y")));
        assert!(a.flag("--record") && !a.flag("--json"));
        let wrong = |s: Syntax, args: &[&str]| parse(s, args).unwrap_err();
        assert_eq!(wrong(Syntax::flow(), &[]), "the following arguments are required: flow");
        assert_eq!(
            wrong(Syntax::flow(), &["x", "--appearance", "blue"]),
            "argument --appearance: invalid choice: 'blue' (choose from 'light', 'dark')"
        );
        assert_eq!(wrong(Syntax::command("stop"), &["--device"]), "argument --device: expected one argument");
        assert_eq!(wrong(Syntax::command("status"), &["foo", "--zzz"]), "unrecognized arguments: foo --zzz");
        assert!(wrong(Syntax::command("log"), &["foo"]).starts_with("argument op: invalid choice: 'foo'"));
        assert_eq!(wrong(Syntax::command("log"), &["wait", "x", "--timeout", "y"]), "argument --timeout: invalid float value: 'y'");
        let log = parse(Syntax::command("log"), &["assert-absent", "a|b", "--lines", "3"]).unwrap();
        assert_eq!((log.get("op"), log.get("pattern"), log.get("--lines")), (Some("assert-absent"), Some("a|b"), Some("3")));
        assert!(parse(Syntax::command("do"), &["-h"]).unwrap().help);
    }

    #[test]
    fn a_do_request_settles_by_itself_and_taps_only_the_prompts_it_declares() {
        let wait = [json!({"type": "wait", "label": "A"})];
        let of = |args: &[&str]| {
            let args: Vec<&str> = ["{}"].iter().chain(args).copied().collect();
            do_request(&wait, false, &parse(Syntax::command("do"), &args).unwrap())
        };
        let plain = json!({"op": "action", "action": wait[0], "wait_for_idle": false});
        assert_eq!(of(&[]), Ok(plain.clone()));
        assert_eq!(of(&["--no-idle-wait"]), Ok(plain));
        assert!(of(&["--idle-wait"]).unwrap().get("wait_for_idle").is_none());
        let labels = of(&["--prompt-labels", "Allow, Don’t Allow"]).unwrap();
        assert_eq!(labels["optional_permission_labels"], json!(["Allow", "Don’t Allow"]));
        assert!(of(&["--prompt-labels", r#"[{"title_contains":"track"}]"#]).unwrap_err().contains("tap"));
        assert_eq!(do_request(&wait, true, &Arguments::default()).unwrap()["op"], "actions");
    }

    #[test]
    fn a_flow_is_prepared_for_the_runner() {
        let of = |spec: Value, appearance, size| prepare_flow(&spec, appearance, size).map(|(p, _)| p);
        let plain = of(json!({"version": 1, "setup": {"wait_for_idle": false, "preferences": {"a": true}}}), None, None).unwrap();
        assert_eq!(plain["setup"], json!({"wait_for_idle": false, "launch_arguments": ["-a", "<true/>"]}));
        let dark = of(json!({"version": 1, "setup": {"launch_arguments": ["-x", 1]}}), Some("dark"), Some("accessibility-large")).unwrap();
        assert_eq!(dark["setup"]["appearance"], "dark");
        assert_eq!(dark["setup"]["launch_arguments"],
            json!(["-UIPreferredContentSizeCategoryName", "UICTContentSizeCategoryAccessibilityL", "-x", "1"]));
        assert!(of(json!({"setup": {"content_size": "huge"}}), None, None).unwrap_err().starts_with("unknown content size 'huge'"));
        let rule = json!({"setup": {"optional_permission_labels": [{"tap": "Allow"}]}});
        assert!(of(rule, None, None).unwrap_err().contains("title_contains"));
        assert_eq!(variant_name("t", Some("dark"), Some("accessibility-medium")), Ok("t@dark@ax-m".into()));
    }

    #[test]
    fn a_failing_expanded_step_is_named_by_the_step_written() {
        let written = [json!({"type": "wait", "label": "A"}), json!({"type": "low_power", "on": true})];
        let (actions, origin) = conditions::expand(&written, None).unwrap();
        let mut report = json!({"status": "fail", "step": 6, "error": "timed out", "results": [{"step": 4, "optional_missing": true}, {"step": 1}]});
        own_steps(&mut report, &written, &actions, &origin);
        assert_eq!(report["results"], json!([{"step": 1}]));
        assert_eq!(do_line(&report, &written, true, &[], &[]), "FAIL actions=2 step=2 type=low_power (wait) error=timed out");
        let flow = [json!({"type": "network_condition", "profile": "Edge"}), json!({"type": "wait"})];
        let (actions, origin) = conditions::expand(&flow, Some("com.example.app")).unwrap();
        let step = actions.iter().position(|a| a["type"] == "set_switch").unwrap() + 1;
        let mut report = json!({"status": "fail", "step": format!("{step:02}_set_switch")});
        own_steps(&mut report, &flow, &actions, &origin);
        assert_eq!(report["step"], "01_network_condition (set_switch)");
        let mut launch = json!({"status": "fail", "step": "launch"});
        own_steps(&mut launch, &flow, &actions, &origin);
        assert_eq!(launch["step"], "launch");
    }

    #[test]
    fn a_line_names_what_the_runner_did_by_itself() {
        let answer = json!({"status": "pass", "wait_for_idle": "unsupported",
            "dismissed": [{"title": "Allow “App” to use your location?", "tapped": "Allow While Using App"}, {"title": "b"}],
            "results": [{"step": 1, "from": "0 seconds|", "to": "2 seconds|"}, {"step": 2, "optional_missing": true},
                {"stable": false, "screenshot": "a"}]});
        assert_eq!(
            notes(&answer),
            " wait_for_idle=unsupported dismissed=[\"Allow “App” to use your location? → Allow While Using App\", \"b → \"] \
             unsettled=a changed=\"0 seconds\"→\"2 seconds\" skipped_optional=2"
        );
        assert_eq!(notes(&json!({"status": "pass", "results": []})), "");
        assert_eq!(do_line(&json!({"status": "pass"}), &[json!({"type": "wait"})], false, &[], &[]), "PASS wait");
    }

    #[test]
    fn pictures_and_dumps_are_saved_under_their_names() {
        let dir = Folder::new("shots");
        let shots: Vec<_> = ["general.png", "step-02", "Upper.PNG"].iter().map(|n| json!({"name": n, "png": "aGk="})).collect();
        let mut answer = json!({"screenshots": shots,
            "results": [{"step": 2, "name": "wifi", "nodes": [{"label": "More Info"}]}, {"step": 3, "nodes": []}, {"step": 4}]});
        let saved = save_screenshots(&mut answer, &dir.0).unwrap();
        assert_eq!(saved, ["general.png", "step-02.png", "Upper.PNG"].map(|n| dir.0.join(n)));
        assert!(answer.get("screenshots").is_none());
        let dumps = save_dumps(&mut answer, &dir.0).unwrap();
        assert_eq!(dumps, ["wifi-ui.json", "step-03-ui.json"].map(|n| dir.0.join(n)));
        assert_eq!(answer["results"][0], json!({"step": 2, "name": "wifi", "path": dumps[0]}));
        let actions = [json!({"type": "screenshot", "name": "general.png"}), json!({"type": "screenshot"}), json!({"type": "wait"})];
        std::fs::write(dir.0.join("failure.png"), "").unwrap();
        assert_eq!(shot_files(&actions, &dir.0, true), saved[..2]);
        assert_eq!(shot_files(&actions, &dir.0, false).len(), 3);
    }

    #[test]
    fn labels_changed_gives_only_the_difference() {
        let dir = Folder::new("labels");
        let of = |labels: Value, mode: &str| label_report(&dir.0, "U", &labels, mode);
        assert_eq!(of(json!(["A", "B"]), "changed"), r#" labels=["A", "B"]"#);
        assert_eq!(of(json!(["A", "C"]), "changed"), r#" labels_added=["C"] labels_gone=["B"]"#);
        assert_eq!(of(json!(["A"]), "none"), "");
        assert_eq!(of(Value::Null, "all"), " labels=[]");
    }

    #[test]
    fn the_last_lines_of_a_log() {
        let text = "a1\nb\na2\na3\n";
        assert_eq!(tail(text, Some("^a"), 2), Ok("a2\na3".into()));
        assert_eq!(tail(text, None, 0), Ok("a1\nb\na2\na3".into()));
        assert!(tail(text, Some("("), 2).is_err());
    }

    #[test]
    fn values_are_shown_as_before() {
        assert_eq!(spaced(&json!({"a": [1, "é"], "b": null})), r#"{"a": [1, "é"], "b": null}"#);
        assert_eq!((shown(&Value::Null), shown(&json!(true)), shown(&json!(1.5))), ("None".into(), "True".into(), "1.5".into()));
        assert!(!truthy(&json!(0)) && !truthy(&json!("")) && truthy(&json!("0")));
    }
}
