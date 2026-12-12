//! A flow's run from start to end, `do` and `shutdown`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value, json};

use super::device::{self, Recorder, Variant, expanded, resolve_simulator, resolved};
use super::lease::{Lease, teardown};
use super::{REUSE, Sim, build, choice, duo, nodes, parse, preferences, proc, session, variable};
use crate::cli::link;
use crate::phone::Result;
use crate::uimap::{self, Trail};
use crate::{evidence, guard, media};

const USAGE: &str = "usage: anytap simulator <flow.json> [options]
       anytap simulator do '<action json or array>' --simulator <udid> [--app <bundle id>]
       anytap simulator start|do|labels|save …    a flow written step by step (start --help)
       anytap simulator shutdown [--simulator <udid>] [--list]

Run a compact JSON-driven iOS Simulator UI flow.

  --reuse-app             skip source freshness checks
  --build-only            build/refresh the cached app and exit without installing or running actions
  --record                record the simulator screen; a PASS keeps <artifacts-root>/<task>/final[-<session>].mp4
  --artifacts-root <dir>  where runs, screenshots and videos go (default <project_root>/build/fast-ui; env FAST_UI_ROOT)
  --artifacts <dir>       override the artifact directory
  --session <name>        group this run under a fan-out session (env FAST_UI_SESSION); `anytap report` collates by it
  --keep-state            leave the seeded setup.preferences in place after the run
  --appearance light|dark run as a matrix variant (overrides setup.appearance; task name gets @<value>)
  --content-size <size>   run as a Dynamic Type variant (overrides setup.content_size; task name gets @<short size>)
  --duo-pose closed|open|book|tabletop
                          set an iPhone Duo pose before launch; task name gets @duo-<pose>
  --duo-orientation portrait|landscape
                          orientation for --duo-pose (default depends on pose); non-default joins its task suffix
  --before                this run shows the bug: a failure at the outcome step is filed as the case's before shot
                          (env ANYTAP_EVIDENCE=0 files nothing)
  --app-log               keep the app's console (stdout/stderr) as <artifacts>/app.log
  --json                  print the complete result JSON";
const DO_USAGE: &str = "usage: anytap simulator do '<action json or array>' [--simulator <udid>] [--app <bundle id>] [--out <dir>] [--prompt-labels <labels>]

Run one action, or a JSON array of actions (stops at the first failure), on what the Simulator shows now.

  --simulator <udid>        env FAST_SIMULATOR
  --app <bundle id>         for launch/terminate and the screen map (env FAST_UI_APP)
  --out <dir>               where screenshots and dumps go (default: here)
  --prompt-labels <labels>  prompt buttons this request may tap on its own: \"Allow, Don’t Allow\", or a JSON array of rules";
const SHUTDOWN_USAGE: &str = "usage: anytap simulator shutdown [--simulator <udid>] [--list]

Shut down every booted simulator, or only the one given.

  --list    only list the booted simulators and the non-Apple apps running on them";
/// metrics.json's keys in the order Python wrote them.
const METRICS: [&str; 26] = [
    "status",
    "task",
    "simulator",
    "session",
    "warnings",
    "expect",
    "variant",
    "step",
    "error",
    "auto_tapped",
    "system_alert_seen",
    "built",
    "total_seconds",
    "steps_seconds",
    "results",
    "artifacts",
    "raw_video",
    "step_labels",
    "video",
    "app_log",
    "lease",
    "prepare",
    "fresh_install",
    "install",
    "state_and_launch",
    "at",
];
/// Simulators made to be thrown away, whose keychain can be emptied.
const DISPOSABLE: [&str; 2] = ["fastwf-", "fastui-"];

/// The time, as `date` writes it.
pub(super) fn now(format: &str) -> String {
    let said =
        std::process::Command::new("date").arg(format).output().ok().and_then(|o| String::from_utf8(o.stdout).ok());
    said.map_or_else(|| std::process::id().to_string(), |s| s.trim().to_owned())
}

fn failed(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

fn new_trail(bundle: &str) -> Option<Trail> {
    (std::env::var("FAST_UI_MAP").as_deref() != Ok("0")).then(|| Trail::new(bundle))
}

/// Adds the run's way through the app to the screen map.
fn finish_trail(sim: &mut Sim) {
    if let Some(mut trail) = sim.trail.take() {
        uimap::record(&trail.finish(), "simulator");
    }
}

/// The pictures still moving when their wait ran out: they are no evidence.
fn unsettled(results: &[Value]) -> String {
    let moving = results.iter().filter(|r| r["stable"] == false);
    let name = |r: &Value| {
        Path::new(r["path"].as_str().unwrap_or("?")).file_name().unwrap_or_default().to_string_lossy().into_owned()
    };
    let names: Vec<String> = moving.map(name).collect();
    if names.is_empty() { String::new() } else { format!(" unsettled={}", names.join(",")) }
}

/// A step's result with its number.
fn numbered(index: usize, result: Value) -> Value {
    let mut result = result;
    result["step"] = json!(index);
    result
}

// MARK: - do

/// Steps on what the Simulator shows now, and one PASS or FAIL line.
pub(super) fn run_do(args: &[String]) -> Result<i32> {
    let parsed = match parse(args, DO_USAGE, &["--simulator", "--app", "--out", "--prompt-labels"], &[], [1, 1]) {
        Ok(parsed) => parsed,
        Err(code) => return Ok(code),
    };
    let option = |name: &str, env: &str| parsed.get(name).map(str::to_owned).or_else(|| variable(env));
    let simulator = option("--simulator", "FAST_SIMULATOR").filter(|s| !s.is_empty());
    let simulator = simulator.ok_or("anytap simulator do needs --simulator <udid> or FAST_SIMULATOR")?;
    let request: Value = serde_json::from_str(&parsed.words[0]).map_err(|e| e.to_string())?;
    let actions = request.as_array().cloned().unwrap_or_else(|| vec![request]);
    duo::check_actions(&actions)?;
    let prompts =
        parsed.get("--prompt-labels").filter(|l| !l.is_empty()).map_or(Ok(Vec::new()), guard::parse_prompt_labels)?;
    if let Some((step, label)) = guard::risky_step(&actions) {
        return Err(format!("step {step}: '{label}' looks destructive; send it alone or add \"confirm\": true"));
    }
    duo::select_toolchain(&simulator, actions.iter().any(|a| a["type"] == "duo"))?;
    let udid = resolve_simulator(&simulator)?;
    let app = option("--app", "FAST_UI_APP").unwrap_or_default();
    let out = resolved(&parsed.get("--out").map_or_else(|| PathBuf::from("."), expanded));
    std::fs::create_dir_all(&out).map_err(|e| failed(&out, e))?;
    let mut sim = Sim::new(&udid);
    let (code, line) = steps(&mut sim, &actions, &prompts, &app, &out);
    println!("{line}");
    Ok(code)
}

/// The exit code and the line.
fn steps(sim: &mut Sim, actions: &[Value], prompts: &[Value], app: &str, out: &Path) -> (i32, String) {
    sim.trail = if app.is_empty() { None } else { new_trail(app) };
    let attempt = |sim: &mut Sim| {
        let mut done = Vec::new();
        for (i, action) in actions.iter().enumerate() {
            match sim.execute(action, out, i + 1, prompts, false, app) {
                Ok(Some(result)) if proc::truthy(&result) => done.push(numbered(i + 1, result)),
                Ok(_) => {}
                Err(e) => return (done, Some((i + 1, e))),
            }
        }
        (done, None)
    };
    let mut results = Vec::new();
    let mut failure: Option<(usize, String)> = None;
    let mut read_error = None;
    let mut labels = Vec::new();
    let mut run = |sim: &mut Sim| -> Result<()> {
        // On a Simulator that is off no step can act (a `terminate` passes doing nothing): the first that says so
        // boots it, and all run again.
        sim.ensure_device_hub()?;
        (results, failure) = attempt(sim);
        if failure.as_ref().is_some_and(|(_, e)| super::not_booted(e)) {
            sim.ensure_booted()?;
            (results, failure) = attempt(sim);
        }
        // The steps ran even when this read fails: sent again, they would tap twice.
        match sim.hierarchy(REUSE) {
            Ok(all) => labels = nodes::visible_labels(&all, 40),
            Err(e) => read_error = Some(e),
        }
        Ok(())
    };
    if let Err(e) = run(sim) {
        failure = failure.or(Some((0, e)));
    }
    finish_trail(sim);
    let kind = |i: usize| proc::plain(&actions[i]["type"]);
    let mut line = if failure.is_some() { "FAIL" } else { "PASS" }.to_owned();
    line += &match (actions.len(), &failure) {
        (0, _) => " none".into(),
        (1, _) => format!(" {}", kind(0)),
        (n, Some((step, _))) if *step > 0 => format!(" actions={n} step={step} type={}", kind(step - 1)),
        (n, _) => format!(" actions={n}"),
    };
    match (&failure, read_error) {
        (Some((_, e)), _) => line += &format!(" error={e}"),
        (None, Some(e)) => line += &format!(" read=failed ({e})"),
        _ => {}
    }
    let with = |ends: &[&str]| -> Vec<String> {
        let paths = results.iter().filter_map(|r| r["path"].as_str());
        paths.filter(|p| ends.iter().any(|e| p.ends_with(e))).map(|p| link(Path::new(p))).collect()
    };
    let shots = with(&[".png", ".jpg", ".jpeg"]);
    if !shots.is_empty() {
        line += &format!(" screenshot{}={}", if shots.len() > 1 { "s" } else { "" }, shots.join(","));
    }
    line += &unsettled(&results);
    let dumps = with(&["-ui.json"]);
    if !dumps.is_empty() {
        line += &format!(" ui={}", dumps.join(","));
    }
    (i32::from(failure.is_some()), format!("{line} labels={}", nodes::listed(&labels)))
}

// MARK: - shutdown

pub(super) fn shutdown(args: &[String]) -> Result<i32> {
    let parsed = match parse(args, SHUTDOWN_USAGE, &["--simulator"], &["--list"], [0, 0]) {
        Ok(parsed) => parsed,
        Err(code) => return Ok(code),
    };
    let simulator = parsed.get("--simulator").filter(|s| !s.is_empty());
    if let Some(simulator) = simulator {
        duo::select_toolchain(simulator, false)?;
    }
    let mut booted = device::list_simulators("booted")?;
    booted.retain(|d| d["state"] == "Booted");
    let wanted = simulator.map(resolve_simulator).transpose()?;
    if let Some(wanted) = &wanted {
        booted.retain(|d| d["udid"] == wanted.as_str());
    }
    let (name, udid) =
        (|d: &Value| device::field(d, "name").to_owned(), |d: &Value| device::field(d, "udid").to_owned());
    if parsed.has("--list") {
        for d in &booted {
            let apps = device::running_apps(&udid(d))?.join(",");
            println!("BOOTED {} ({}) apps={}", name(d), udid(d), if apps.is_empty() { "none" } else { &apps });
        }
        println!("LIST booted={}", booted.len());
        return Ok(0);
    }
    for d in &booted {
        device::stop_stale_recorder(&udid(d));
        let args = proc::words(&["xcrun", "simctl", "shutdown", &udid(d)]);
        proc::checked(&args, proc::Options { timeout: Some(60.0), ..Default::default() })?;
        duo::clear_display(&udid(d));
    }
    // One already off must not boot with an old choice of display either.
    if let Some(wanted) = wanted.filter(|_| booted.is_empty()) {
        duo::clear_display(&wanted);
    }
    let names: Vec<String> = booted.iter().map(|d| format!("{} ({})", name(d), udid(d))).collect();
    println!(
        "{}",
        if names.is_empty() {
            "SHUTDOWN none booted".into()
        } else {
            format!("SHUTDOWN simulators={}", names.join(", "))
        }
    );
    Ok(0)
}

// MARK: - Flow

struct Flow {
    spec: Value,
    /// The flow's folder.
    base: PathBuf,
    app: Value,
    setup: Value,
    bundle: String,
    /// The task's name, with its variant.
    name: String,
    variant: Variant,
    fresh: bool,
    project: PathBuf,
    artifacts: PathBuf,
    /// The caller chose where the runs go: theirs are not emptied.
    chosen: bool,
    session: String,
    reuse_app: bool,
    build_only: bool,
    keep_state: bool,
    before: bool,
    app_log: bool,
    json: bool,
    // What the run came to.
    started: Instant,
    seconds: Map<String, Value>,
    step: String,
    built: bool,
    results: Vec<Value>,
    recorder: Option<Recorder>,
    step_labels: Vec<Value>,
    warnings: Vec<Value>,
    console: Option<PathBuf>,
    video: Option<PathBuf>,
}

pub(super) fn flow(args: &[String]) -> Result<i32> {
    let valued = [
        "--artifacts-root",
        "--session",
        "--appearance",
        "--content-size",
        "--duo-pose",
        "--duo-orientation",
        "--artifacts",
    ];
    let flags = ["--reuse-app", "--build-only", "--record", "--keep-state", "--before", "--app-log", "--json"];
    let parsed = match parse(args, USAGE, &valued, &flags, [1, 1]) {
        Ok(parsed) => parsed,
        Err(code) => return Ok(code),
    };
    let chosen = |name: &str, allowed: &[&str]| choice(&parsed, USAGE, name, allowed);
    let variant = (|| {
        Ok(Variant {
            appearance: chosen("--appearance", &device::APPEARANCES)?,
            content_size: chosen("--content-size", &device::allowed("content_size"))?,
            pose: chosen("--duo-pose", &duo::POSES)?,
            orientation: chosen("--duo-orientation", &duo::ORIENTATIONS)?,
        })
    })();
    let variant = match variant {
        Ok(variant) => variant,
        Err(code) => return Ok(code),
    };
    let path = resolved(&expanded(&parsed.words[0]));
    let unread = |e: &dyn std::fmt::Display| format!("cannot read flow {}: {e}", path.display());
    let text = std::fs::read(&path).map_err(|e| unread(&e))?;
    let spec: Value = serde_json::from_slice(&text).map_err(|e| unread(&e))?;
    if spec["version"] != 1 {
        return Err("flow version must be 1".into());
    }
    let base = path.parent().unwrap_or(Path::new("/")).to_owned();
    let app = build::required(&spec, "app", "flow")?.clone();
    let setup = spec.get("setup").cloned().unwrap_or(json!({}));
    let variant = Variant::of(&setup, variant)?;
    let name = variant.name(&build::required_text(&spec, "name", "flow")?);
    let simulator = build::required_text(&app, "simulator", "app")?;
    duo::select_toolchain(&simulator, variant.pose.is_some())?;
    let udid = resolve_simulator(&simulator)?;
    let bundle = build::required_text(&app, "bundle_id", "app")?;
    let actions = build::required(&spec, "actions", "flow")?.as_array().ok_or("actions must be a list")?;
    duo::check_actions(actions)?;
    let fresh = session::fresh(&setup, &app);
    if fresh && app.get("prebuilt").is_some_and(proc::truthy) && app["app_path"].as_str().is_none_or(str::is_empty) {
        return Err("prebuilt app without app_path cannot be fresh-installed".into());
    }
    let project = build::project_root(&app, &base);
    let folder = |name: &str| parsed.get(name).filter(|v| !v.is_empty()).map(|v| resolved(&expanded(v)));
    let own_root = folder("--artifacts-root").or_else(|| variable("FAST_UI_ROOT").map(|r| resolved(&expanded(&r))));
    let own_artifacts = folder("--artifacts");
    let root = own_root.clone().unwrap_or_else(|| project.join("build/fast-ui"));
    let start: String = udid.chars().take(8).collect();
    let stamp = format!("{}-{start}-{}", now("+%Y%m%d-%H%M%S"), std::process::id());
    let artifacts = own_artifacts.clone().unwrap_or_else(|| root.join(&name).join(stamp));
    media::prune_artifacts(&root, proc::float(&json!(variable("FAST_UI_KEEP_DAYS").unwrap_or_else(|| "3".into())))?);
    std::fs::create_dir_all(&artifacts).map_err(|e| failed(&artifacts, e))?;
    let display = variant.pose.as_deref().map(duo::display_of);
    let run = Flow {
        recorder: parsed.has("--record").then(|| Recorder::new(artifacts.join("run.mp4"), display)),
        chosen: own_root.is_some() || own_artifacts.is_some(),
        session: parsed.get("--session").map(str::to_owned).or_else(|| variable("FAST_UI_SESSION")).unwrap_or_default(),
        reuse_app: parsed.has("--reuse-app"),
        build_only: parsed.has("--build-only"),
        keep_state: parsed.has("--keep-state"),
        before: parsed.has("--before"),
        app_log: parsed.has("--app-log"),
        json: parsed.has("--json"),
        started: Instant::now(),
        seconds: Map::new(),
        step: "prepare".into(),
        built: false,
        results: Vec::new(),
        step_labels: Vec::new(),
        warnings: Vec::new(),
        console: None,
        video: None,
        spec,
        base,
        app,
        setup,
        bundle,
        name,
        variant,
        fresh,
        project,
        artifacts,
    };
    run.run(&path, Sim::new(&udid))
}

impl Flow {
    fn run(mut self, path: &Path, mut sim: Sim) -> Result<i32> {
        if !self.build_only {
            // Two runs on one Simulator would tap into each other.
            let began = Instant::now();
            let mut lease = Lease::new(&sim.udid, path);
            if let Err(e) = lease.acquire_as_set() {
                eprintln!("BUSY task={} error={e}", self.name);
                return Ok(3);
            }
            self.took("lease", began);
            lease.touch("bundle_id", json!(self.bundle));
            let seeds = session::seeds(&self.setup);
            if !seeds.is_empty() {
                lease.touch("preferences", json!(seeds.keys().collect::<Vec<_>>()));
            }
            sim.lease = Some(lease);
        }
        sim.trail = new_trail(&self.bundle);
        proc::watch_signals();
        let done = self.steps(&mut sim).and_then(|()| if self.build_only { Ok(()) } else { self.passed(&mut sim) });
        let interrupted = done.as_ref().err().and(proc::interrupted());
        // What follows undoes the run, also after a signal.
        proc::undoing();
        let code = match (&done, interrupted) {
            (Ok(()), _) => Ok(0),
            (Err(_), Some(why)) => self.interrupted(&mut sim, &why).map(|()| 130),
            (Err(e), None) => self.failed(&mut sim, e).map(|()| 1),
        };
        sim.collect_app_log(&self.artifacts);
        if self.build_only || self.step == "prepare" {
            sim.trail = None;
        }
        finish_trail(&mut sim);
        if let Some(mut lease) = sim.lease.take() {
            let seeds = session::seeds(&self.setup);
            teardown(&sim.udid, &self.bundle, &lease.journal, &sim.previous_ui, &seeds, self.fresh, self.keep_state);
            lease.release(true);
        }
        code
    }

    fn total(&self) -> f64 {
        proc::rounded(self.started.elapsed().as_secs_f64(), 3)
    }

    fn took(&mut self, step: &str, began: Instant) {
        self.seconds.insert(step.into(), json!(proc::rounded(began.elapsed().as_secs_f64(), 3)));
    }

    /// One phase of the run.
    fn phase<T>(&mut self, step: &str, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.step = step.into();
        let began = Instant::now();
        let done = work(self);
        self.took(step, began);
        done
    }

    fn steps(&mut self, sim: &mut Sim) -> Result<()> {
        if self.app_log && sim.lease.is_some() {
            sim.start_app_log(&self.bundle, &device::app_log_dir())?;
        }
        let app_path = self.phase("prepare", |run| {
            let (path, built) = build::prepare(sim, &run.app, &run.base, run.reuse_app)?;
            run.built = built;
            Ok(path)
        })?;
        if self.build_only {
            let app = app_path.map_or("installed".into(), |p| link(&p));
            println!("READY task={} build={} app={app} total={:.1}s", self.name, self.said_built(), self.total());
            return Ok(());
        }
        if self.recorder.is_none() {
            device::stop_stale_recorder(&sim.udid);
        }
        if self.fresh {
            let app = app_path.ok_or("no app to install")?;
            self.phase("fresh_install", |run| run.install_afresh(sim, &app))?;
        } else if let Some(app) = app_path.filter(|_| !self.app.get("prebuilt").is_some_and(proc::truthy)) {
            self.phase("install", |run| {
                match build::install_if_changed(&sim.udid, &run.bundle, &app)? {
                    Some(build::Installed::Updated) => {
                        eprintln!("NOTE installed the current build of {} over the older one (data kept)", run.bundle);
                    }
                    Some(build::Installed::New) => {
                        eprintln!("NOTE installed {}: it was not on the simulator", run.bundle)
                    }
                    None => {}
                }
                Ok(())
            })?;
        }
        self.phase("state_and_launch", |run| run.launch(sim))?;
        let prompts = session::prompts(&self.setup);
        let settles = self.setup.get("settle_after_actions").is_some_and(proc::truthy);
        let actions = self.spec["actions"].as_array().cloned().unwrap_or_default();
        for (i, action) in actions.iter().enumerate() {
            let index = i + 1;
            let step = format!("{index:02}_{}", action.get("type").map_or("unknown".into(), proc::plain));
            sim.step = step.clone();
            let result =
                self.phase(&step, |run| sim.execute(action, &run.artifacts, index, &prompts, settles, &run.bundle))?;
            if let Some(recorder) = &self.recorder {
                // A reviewer checks the words here, not in the video's frames.
                let known = result.as_ref().and_then(|r| r.get("labels")).cloned();
                let at = proc::rounded(recorder.elapsed(), 2);
                let labels = known.unwrap_or_else(|| {
                    json!(sim.hierarchy(REUSE).map(|all| nodes::visible_labels(&all, 40)).unwrap_or_default())
                });
                self.step_labels.push(json!({"step": step, "at": at, "labels": labels}));
            }
            if let Some(result) = result.filter(proc::truthy) {
                self.results.push(numbered(index, result));
            }
        }
        // A system alert that covered the app may have taken the flow's taps.
        sim.step = "end".into();
        self.phase("system_alert_check", |_| sim.hierarchy(0.0))?;
        self.warnings =
            sim.alerts.iter().map(|(title, step)| json!({"system_alert_seen": title, "step": step})).collect();
        if !self.warnings.is_empty() && self.setup["system_alert"] == "fail" {
            return Err(format!("system alert covered the app: {}", proc::dumps(&json!(self.warnings))));
        }
        Ok(())
    }

    fn install_afresh(&mut self, sim: &Sim, app: &Path) -> Result<()> {
        // The keychain outlives an app, with the last run's tokens; a reset empties every app's, so it is for
        // Simulators made to be thrown away, or when the flow says so.
        let reset = match self.setup.get("reset_keychain").filter(|v| !v.is_null()) {
            Some(v) => proc::truthy(v),
            None => DISPOSABLE.iter().any(|p| device::simulator_name(&sim.udid).starts_with(p)),
        };
        let mut keychain = None;
        if reset {
            keychain = proc::start(&proc::words(&["xcrun", "simctl", "keychain", &sim.udid, "reset"]));
        }
        session::reinstall(&sim.udid, &self.bundle, app)?;
        if let Some(child) = &mut keychain {
            proc::finish(child, 60.0);
        }
        Ok(())
    }

    fn launch(&mut self, sim: &mut Sim) -> Result<()> {
        let applied = sim.apply_settings(&self.variant);
        if !sim.previous_ui.is_empty() {
            sim.journal_settings();
        }
        applied?;
        let restarts = self.setup.get("relaunch").is_none_or(proc::truthy);
        let udid = sim.udid.clone();
        let mut keep = |before: Value| sim.journal("app_preferences_before", before);
        preferences::set(&udid, &self.bundle, &session::seeds(&self.setup), self.fresh || restarts, Some(&mut keep))?;
        // An orientation is measured on the app under test: the one left open may turn other ways. The pose's own comes
        // first, so a recording has the launch too.
        let turned = self
            .variant
            .pose
            .as_deref()
            .filter(|p| self.variant.orientation.as_deref().is_some_and(|o| o != duo::default_orientation(p)));
        if let Some(pose) = &self.variant.pose {
            sim.set_pose(pose, self.variant.orientation.as_deref().filter(|_| turned.is_none()))?;
        }
        if let Some(recorder) = &mut self.recorder {
            recorder.start(sim)?;
        }
        if let Some(trail) = &mut sim.trail {
            trail.gesture(&json!({"type": "launch"}));
        }
        // A kept app may still run, on whatever screen it was left.
        let mut restart = !self.fresh && restarts;
        if sim.keeps_log() && !self.fresh && !restart {
            restart = true;
            eprintln!(
                "NOTE --app-log restarts {} (relaunch: false is ignored): the console of an app that is already running cannot be kept",
                self.bundle
            );
        }
        let arguments: Vec<String> =
            self.setup["launch_arguments"].as_array().into_iter().flatten().map(proc::plain).collect();
        sim.launch(&self.bundle, &arguments, restart)?;
        if let Some(pose) = turned {
            sim.set_pose(pose, self.variant.orientation.as_deref())?;
        }
        Ok(())
    }

    // MARK: - Results

    fn said_built(&self) -> &'static str {
        if self.built { "yes" } else { "skip" }
    }

    /// What every result has.
    fn payload(&self, sim: &Sim, status: &str) -> Value {
        let mut payload = json!({
            "status": status, "task": self.name, "simulator": sim.udid, "session": self.session, "built": self.built,
            "total_seconds": self.total(), "steps_seconds": self.seconds, "results": self.results, "artifacts": self.artifacts,
        });
        if let Some(console) = &self.console {
            payload["app_log"] = json!(console);
        }
        if status == "interrupted" {
            return payload;
        }
        let tapped = sim.auto_tapped.borrow();
        if !tapped.is_empty() {
            payload["auto_tapped"] = json!(*tapped);
        }
        if let Some(expect) = self.spec.get("expect").filter(|e| proc::truthy(e)) {
            payload["expect"] = expect.clone();
        }
        let variant = self.variant.json();
        if !variant.is_empty() {
            payload["variant"] = json!(variant);
        }
        if self.recorder.is_some() {
            payload["step_labels"] = json!(self.step_labels);
        }
        if let Some(video) = &self.video {
            payload["video"] = json!(video);
        }
        payload
    }

    fn write(&self, payload: &Value) -> Result<()> {
        let path = self.artifacts.join("metrics.json");
        std::fs::write(&path, shown(payload) + "\n").map_err(|e| failed(&path, e))
    }

    /// Where the runs of this task are.
    fn publish(&mut self, passed: bool) {
        let Some(recorder) = &self.recorder else { return };
        let clip = media::shrink_video(&recorder.path, None).unwrap_or_else(|| recorder.path.clone());
        let task = self.artifacts.parent().unwrap_or(&self.artifacts);
        self.video = media::publish_video(task, &clip, passed, &self.session);
    }

    fn passed(&mut self, sim: &mut Sim) -> Result<()> {
        // Before the video is encoded: the app goes on printing meanwhile.
        self.console = sim.collect_app_log(&self.artifacts);
        if let Some(recorder) = &mut self.recorder {
            recorder.stop();
            self.publish(true);
        }
        let mut payload = self.payload(sim, "pass");
        if !self.warnings.is_empty() {
            payload["warnings"] = json!(self.warnings);
        }
        self.write(&payload)?;
        let filed = self.file_evidence(sim, &mut payload, true);
        if self.json {
            println!("{}", shown(&payload));
            return Ok(());
        }
        let mut tail = String::new();
        if let Some(motion) = self.results.iter().rev().find_map(|r| r["motion_ratio"].as_f64()) {
            tail += &format!(" motion={motion:.6}");
        }
        if let Some(labels) = self.results.iter().rev().find_map(|r| r.get("labels")) {
            tail += &format!(" labels={}", proc::dumps(labels));
        }
        if let Some(video) = &self.video {
            tail += &format!(" video={}", link(video));
        }
        if !self.warnings.is_empty() {
            let seen = |w: &Value| format!("{} @{}", proc::plain(&w["system_alert_seen"]), proc::plain(&w["step"]));
            tail += &format!(
                " WARN system_alert_seen={}",
                nodes::listed(&self.warnings.iter().map(seen).collect::<Vec<_>>())
            );
        }
        tail += &unsettled(&self.results);
        if let Some(console) = &self.console {
            tail += &format!(" app_log={}", link(console));
        }
        let (name, total, built) = (&self.name, self.total(), self.said_built());
        println!("PASS task={name} total={total:.1}s build={built}{tail} artifacts={}{filed}", link(&self.artifacts));
        Ok(())
    }

    /// Stops fast: the clip as it is.
    fn interrupted(&mut self, sim: &mut Sim, why: &str) -> Result<()> {
        self.console = sim.collect_app_log(&self.artifacts).or(self.console.take());
        if let Some(recorder) = &mut self.recorder {
            recorder.stop();
        }
        let mut payload = self.payload(sim, "interrupted");
        payload["step"] = json!(self.step);
        payload["error"] = json!(why);
        if let Some(recorder) = self.recorder.as_ref().filter(|r| r.path.exists()) {
            payload["raw_video"] = json!(recorder.path);
        }
        self.write(&payload)?;
        let (name, step, total) = (&self.name, &self.step, self.total());
        eprintln!(
            "INTERRUPTED task={name} step={step} total={total:.1}s error={why} artifacts={}",
            link(&self.artifacts)
        );
        Ok(())
    }

    fn failed(&mut self, sim: &mut Sim, error: &str) -> Result<()> {
        let at = self.recorder.as_ref().map_or(0.0, Recorder::elapsed);
        self.console = sim.collect_app_log(&self.artifacts).or(self.console.take());
        if let Some(recorder) = &mut self.recorder {
            recorder.stop();
            self.publish(false);
        }
        if sim.screenshot(&self.artifacts.join("failure.png"), None).is_ok()
            && let Ok(all) = sim.hierarchy(0.0)
            && nodes::write_dump(&self.artifacts.join("failure-ui.json"), &all).is_ok()
            && self.recorder.as_ref().is_some_and(|r| r.started.is_some())
        {
            let labels = nodes::visible_labels(&all, 40);
            self.step_labels.push(json!({"step": self.step, "at": proc::rounded(at, 2), "labels": labels}));
        }
        let mut payload = self.payload(sim, "fail");
        payload["step"] = json!(self.step);
        payload["error"] = json!(error);
        let seen: Vec<Value> = sim.alerts.iter().map(|(title, step)| json!({"alert": title, "step": step})).collect();
        if !seen.is_empty() {
            payload["system_alert_seen"] = json!(seen);
        }
        self.write(&payload)?;
        let filed = self.file_evidence(sim, &mut payload, false);
        if self.json {
            println!("{}", shown(&payload));
            return Ok(());
        }
        let mut tail = self.video.as_ref().map(|v| format!(" video={}", link(v))).unwrap_or_default();
        if let Some(console) = &self.console {
            tail += &format!(" app_log={}", link(console));
        }
        let (name, step, total) = (&self.name, &self.step, self.total());
        eprintln!(
            "FAIL task={name} step={step} total={total:.1}s error={error}{tail} artifacts={}{filed}",
            link(&self.artifacts)
        );
        Ok(())
    }

    // MARK: - Evidence

    /// Files the run for a pull request, if it counts: the end of the result line. The result stands whatever comes.
    fn file_evidence(&mut self, sim: &Sim, payload: &mut Value, passed: bool) -> String {
        match self.filed(sim, payload, passed) {
            Ok(Some(dir)) => format!(" evidence={}", link(&dir)),
            Ok(None) => String::new(),
            Err(e) => {
                payload["evidence_error"] = json!(e);
                format!(" evidence_error={e}")
            }
        }
    }

    /// The pictures the run saved, in the order of its steps.
    fn shots(&self, passed: bool) -> Vec<PathBuf> {
        let mut shots: Vec<PathBuf> = Vec::new();
        for (i, a) in
            self.spec["actions"].as_array().into_iter().flatten().enumerate().filter(|(_, a)| a["type"] == "screenshot")
        {
            let name = a.get("name").map_or(format!("step-{:02}.png", i + 1), proc::plain);
            let path = self.artifacts.join(name);
            if path.is_file() && !shots.contains(&path) {
                shots.push(path);
            }
        }
        let failure = self.artifacts.join("failure.png");
        if !passed && failure.is_file() {
            shots.push(failure);
        }
        shots
    }

    fn filed(&mut self, sim: &Sim, payload: &mut Value, passed: bool) -> Result<Option<PathBuf>> {
        let wanted = &self.spec["evidence"];
        if *wanted == false || std::env::var("ANYTAP_EVIDENCE").as_deref() == Ok("0") {
            return Ok(None);
        }
        let name = device::simulator_name(&sim.udid);
        let name = if name.is_empty() { sim.udid.chars().take(8).collect() } else { name };
        let shots = self.shots(passed);
        let before = self.before || wanted["role"] == "before";
        let none = Vec::new();
        let actions = self.spec["actions"].as_array().unwrap_or(&none);
        let run = evidence::Run {
            spec: &self.spec,
            root: &self.project,
            task: &self.name,
            device: &name,
            before,
            passed,
            step: &self.step,
            shots: &shots,
            video: None,
        };
        let filed = evidence::file(&run)?;
        let mut dir = filed.as_ref().map(|f| f.dir.clone());
        let clip = self.video.clone().filter(|v| v.is_file() && evidence::counts(passed, before, &self.step, actions));
        let mut kept = None;
        if let Some(clip) = &clip {
            let Some(folder) = evidence::folder(&self.project, &wanted.as_object().cloned().unwrap_or_default()) else {
                return Ok(None);
            };
            let case = wanted["case"].as_str().filter(|c| !c.is_empty()).map(str::to_owned);
            let case = evidence::safe(&case.unwrap_or_else(|| format!("{}-{name}", self.name)));
            let suffix = clip.extension().map_or("mp4".into(), |e| e.to_string_lossy());
            let target = folder.path.join(format!("{case}{}.{suffix}", if before { "-before" } else { "" }));
            let partial = folder.path.join(format!(".{case}.partial"));
            std::fs::create_dir_all(&folder.path)
                .and_then(|()| std::fs::copy(clip, &partial))
                .and_then(|_| std::fs::rename(&partial, &target))
                .map_err(|e| failed(&target, e))?;
            dir = Some(folder.path);
            kept = Some(target);
        }
        let Some(dir) = dir else { return Ok(None) };
        payload["evidence"] = json!(dir);
        payload["evidence_shots"] = json!(filed.map(|f| f.shots).unwrap_or_default());
        let emptied = passed && !self.chosen;
        if emptied {
            self.video = kept;
            match &self.video {
                Some(video) => payload["video"] = json!(video),
                None => drop(payload.as_object_mut().and_then(|p| p.remove("video"))),
            }
        }
        self.write(payload)?;
        if emptied {
            tidy(&self.artifacts, clip.as_deref());
        }
        Ok(Some(dir))
    }
}

/// A result as metrics.json has it.
fn shown(payload: &Value) -> String {
    proc::ascii(&proc::indented(payload, &METRICS, 2))
}

/// Leaves of a filed run what is still read: its result and the app's console.
fn tidy(artifacts: &Path, clip: Option<&Path>) {
    for entry in std::fs::read_dir(artifacts).into_iter().flatten().flatten() {
        if entry.file_name() == "metrics.json" || entry.file_name() == "app.log" {
            continue;
        }
        let path = entry.path();
        let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
    if let Some(clip) = clip.filter(|c| c.parent() != Some(artifacts)) {
        let _ = std::fs::remove_file(clip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    const A: &str = r#"[{"type": "Application", "AXLabel": "Demo", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}},
        {"type": "Button", "AXLabel": "Go", "frame": {"x": 0, "y": 100, "width": 100, "height": 40}}]"#;

    fn answer(out: &str) -> Result<proc::Output> {
        Ok(proc::Output { out: out.into(), ..Default::default() })
    }

    fn request(actions: Value, app: &str) -> (i32, String) {
        let actions = actions.as_array().cloned().unwrap_or_else(|| vec![actions]);
        steps(&mut Sim::new("SIM"), &actions, &[], app, Path::new("/tmp"))
    }

    #[test]
    fn a_request_acts_on_what_is_shown() {
        proc::tests::fake(|args| answer(if args[1] == "describe-ui" { A } else { "" }));
        assert_eq!(
            request(json!({"type": "tap_label", "label": "Go"}), ""),
            (0, r#"PASS tap_label labels=["Demo", "Go"]"#.into())
        );
        assert!(!proc::tests::calls().iter().any(|c| c[0] == "xcrun"));
        let (code, line) =
            request(json!([{"type": "pause"}, {"type": "tap_label", "label": "No", "timeout": 0.01}]), "");
        assert!(
            code == 1
                && line.starts_with("FAIL actions=2 step=2 type=tap_label error=timed out")
                && line.ends_with(r#"labels=["Demo", "Go"]"#),
            "{line}"
        );
        let reads = || proc::tests::calls().iter().filter(|c| c[1] == "describe-ui").count();
        proc::tests::fake(|args| answer(if args[1] == "describe-ui" { A } else { "" }));
        request(json!({"type": "wait", "label": "Go"}), "");
        assert_eq!(reads(), 1);
    }

    #[test]
    fn a_failed_last_read_fails_no_step() {
        let reads = Cell::new(0);
        proc::tests::fake(move |args| {
            if args[1] == "describe-ui" {
                reads.set(reads.get() + 1);
                return if reads.get() > 1 { Err("gone".into()) } else { answer(A) };
            }
            answer("")
        });
        let (code, line) = request(json!({"type": "tap_label", "label": "Go"}), "");
        assert!(
            code == 0 && line.starts_with("PASS tap_label read=failed (describe-ui failed 3 times: gone) labels=[]"),
            "{line}"
        );
    }

    #[test]
    fn a_simulator_that_is_off_is_booted_and_all_runs_again() {
        let booted = Rc::new(Cell::new(false));
        proc::tests::fake(move |args| match args.get(2).map_or("", String::as_str) {
            "boot" => {
                booted.set(true);
                answer("")
            }
            "launch" if !booted.get() => Ok(proc::Output {
                code: 149,
                err: "Unable to lookup in current state: Shutdown".into(),
                ..Default::default()
            }),
            _ => answer(if args[1] == "describe-ui" { A } else { "" }),
        });
        let (code, line) =
            request(json!([{"type": "terminate"}, {"type": "launch"}, {"type": "wait", "label": "Go"}]), "a.b");
        assert_eq!((code, line.as_str()), (0, r#"PASS actions=3 labels=["Demo", "Go"]"#));
        let all = |verb: &str| proc::tests::calls().iter().filter(|c| c.get(2).is_some_and(|v| v == verb)).count();
        assert_eq!((all("boot"), all("terminate"), all("launch")), (1, 2, 2));
    }

    #[test]
    fn results_are_told_in_the_line() {
        let results = [
            json!({"path": "/a/b.png", "stable": false}),
            json!({"path": "/a/c.png", "stable": true}),
            json!({"stable": null}),
        ];
        assert_eq!(unsettled(&results), " unsettled=b.png");
        assert_eq!(numbered(2, json!({"count": 1})), json!({"step": 2, "count": 1}));
    }

    fn spec(dir: &Path, actions: Value, setup: Value) -> String {
        let flow = dir.join("flow.json");
        let app = json!({"bundle_id": "com.example.app", "prebuilt": true, "simulator": format!("RUN-{}", dir.file_name().unwrap().to_string_lossy()), "project_root": dir});
        std::fs::write(
            &flow,
            json!({"version": 1, "name": "x", "evidence": false, "actions": actions, "setup": setup, "app": app})
                .to_string(),
        )
        .unwrap();
        flow.to_string_lossy().into_owned()
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("anytap-run-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    fn metrics(dir: &Path) -> Value {
        let run = std::fs::read_dir(dir.join("build/fast-ui/x")).unwrap().flatten().next().unwrap().path();
        serde_json::from_slice(&std::fs::read(run.join("metrics.json")).unwrap()).unwrap()
    }

    #[test]
    fn a_flow_runs_and_undoes_what_it_changed() {
        let dir = folder("pass");
        proc::tests::fake(|args| answer(if args[1] == "describe-ui" { A } else { "" }));
        let path = spec(
            &dir,
            json!([{"type": "wait", "label": "Go"}, {"type": "status_bar", "time": "9:41"}]),
            json!({"preferences": {"seen": true}}),
        );
        assert_eq!(flow(&[path]), Ok(0));
        let said = metrics(&dir);
        assert_eq!((said["status"].as_str(), said["built"].as_bool()), (Some("pass"), Some(false)));
        assert!(
            said["steps_seconds"]["01_wait"].is_number() && said["steps_seconds"]["system_alert_check"].is_number()
        );
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c[2..].join(" ")).collect();
        for wanted in ["launch --terminate-running-process ", "status_bar ", "terminate ", "spawn "] {
            assert!(calls.iter().any(|c| c.starts_with(wanted)), "{wanted}: {calls:?}");
        }
        let cleared = calls.iter().position(|c| c.ends_with(" clear"));
        assert!(cleared > calls.iter().position(|c| c.contains(" override ")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_flow_that_fails_says_where() {
        let dir = folder("fail");
        proc::tests::fake(|args| answer(if args[1] == "describe-ui" { A } else { "" }));
        let path = spec(&dir, json!([{"type": "edge_swipe", "at": "middle"}]), json!({}));
        assert_eq!(flow(&[path]), Ok(1));
        let said = metrics(&dir);
        assert_eq!((said["status"].as_str(), said["step"].as_str()), (Some("fail"), Some("01_edge_swipe")));
        assert_eq!(said["error"], "could not convert string to float: 'middle'");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_flow_that_cannot_run_is_refused() {
        let dir = folder("refused");
        let wrong = |change: &dyn Fn(&mut Value)| {
            let path = spec(&dir, json!([]), json!({}));
            let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            change(&mut v);
            std::fs::write(&path, v.to_string()).unwrap();
            flow(&[path]).unwrap_err()
        };
        assert_eq!(wrong(&|v| v["version"] = json!(2)), "flow version must be 1");
        assert_eq!(wrong(&|v| drop(v.as_object_mut().unwrap().remove("app"))), "missing 'app' in flow");
        assert_eq!(
            wrong(&|v| v["setup"] = json!({"fresh_install": true})),
            "prebuilt app without app_path cannot be fresh-installed"
        );
        assert_eq!(
            wrong(&|v| v["setup"] = json!({"duo_pose": "book", "duo_orientation": "portrait"})),
            "duo variant: book is a vertical fold and requires landscape orientation"
        );
        assert!(flow(&["/nope.json".into()]).unwrap_err().starts_with("cannot read flow /nope.json: "));
        assert_eq!(flow(&["x.json".into(), "--appearance".into(), "blue".into()]), Ok(2));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
