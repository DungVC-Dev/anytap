//! The app a flow tests: built when its sources changed, in a cache its project's worktrees share.

use std::collections::BTreeSet;
use std::fs::File;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::device::{expanded, resolved};
use super::{Sim, proc, variable};
use crate::cli::home;
use crate::phone::Result;

const SOURCES: [&str; 26] = [
    "c",
    "cc",
    "cpp",
    "entitlements",
    "gif",
    "h",
    "jpeg",
    "jpg",
    "json",
    "m",
    "mm",
    "mp3",
    "mp4",
    "otf",
    "pbxproj",
    "pdf",
    "plist",
    "png",
    "strings",
    "swift",
    "ttf",
    "wav",
    "xcconfig",
    "xcprivacy",
    "xcstrings",
    "xib",
];
const METADATA: &str = ".fastui-repo.json";
/// What a run-script phase finds in place of SwiftLint.
const SHIM: &str = "#!/bin/sh\necho \"note: swiftlint skipped by anytap simulator (skip_lint)\"\nexit 0\n";
/// The same as a function, which sh and bash prefer to any PATH.
const SHIM_FUNCTION: &str = "() { echo 'note: swiftlint skipped by anytap simulator (skip_lint)'; return 0; }";
const FUNCTION_SHELLS: [&str; 4] = ["/bin/sh", "/bin/bash", "/usr/bin/env bash", "/usr/bin/env sh"];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a regex")
}

static SCRIPT_PHASE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)isa = PBXShellScriptBuildPhase;(.*?)\n\t\t\};"));
static SWIFTLINT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bswiftlint\b"));

pub(super) fn required<'a>(map: &'a Value, key: &str, context: &str) -> Result<&'a Value> {
    map.get(key).ok_or_else(|| format!("missing '{key}' in {context}"))
}

pub(super) fn required_text(map: &Value, key: &str, context: &str) -> Result<String> {
    required(map, key, context).map(proc::plain)
}

/// A path the flow gives, from the flow's folder.
pub(super) fn path_of(value: &str, base: &Path) -> PathBuf {
    resolved(&base.join(expanded(value)))
}

fn set<'a>(app: &'a Value, key: &str) -> Option<&'a str> {
    app[key].as_str().filter(|s| !s.is_empty())
}

pub(super) fn project_root(app: &Value, base: &Path) -> PathBuf {
    path_of(app["project_root"].as_str().unwrap_or("."), base)
}

fn failed(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

/// Everything under `root`, links not followed.
fn walk(root: &Path, each: &mut dyn FnMut(&Path)) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        each(&path);
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            walk(&path, each);
        }
    }
}

// MARK: - DerivedData

fn cache_root() -> PathBuf {
    let set = variable("ANYTAP_DERIVED_DATA_ROOT").map(|d| expanded(&d));
    resolved(&set.unwrap_or_else(|| home().join("Library/Caches/anytap/dd")))
}

/// The repository's folder, the same for all its worktrees; a project outside git stands for itself.
fn git_common_dir(project: &Path) -> PathBuf {
    let found = proc::run_for(&["git", "-C", &project.to_string_lossy(), "rev-parse", "--git-common-dir"], 10.0);
    match found.ok().filter(|o| o.code == 0 && !o.out.trim().is_empty()) {
        Some(o) => resolved(&project.join(expanded(o.out.trim()))),
        None => resolved(project),
    }
}

fn cache_key(project: &Path, common: &Path) -> String {
    let file_name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let name = if common.ends_with(".git") { file_name(common.parent().unwrap_or(common)) } else { file_name(project) };
    let safe = re(r"[^A-Za-z0-9._-]+").replace_all(&name, "-").trim_matches(['-', '.', '_']).to_owned();
    let mut sha = proc::Sha256::new();
    sha.update(common.to_string_lossy().as_bytes());
    format!("{}-{}", if safe.is_empty() { "repo" } else { &safe }, &sha.hex()[..10])
}

#[derive(Debug, PartialEq)]
struct Locations {
    derived_data: PathBuf,
    app: Option<PathBuf>,
    /// The repository, when DerivedData is its shared cache.
    common: Option<PathBuf>,
}

fn locations(app: &Value, base: &Path) -> Locations {
    let project = project_root(app, base);
    let legacy = project.join("build/fast-ui-dd");
    let own_data = set(app, "derived_data").map(|p| path_of(p, base));
    let own_app = set(app, "app_path").map(|p| path_of(p, base));
    let in_legacy = own_app.as_ref().is_some_and(|p| p.starts_with(&legacy));
    let asked = own_data.as_ref() == Some(&legacy) || (own_data.is_none() && in_legacy);
    let moves = asked && (own_app.is_none() || in_legacy);
    if let Some(derived_data) = own_data.filter(|_| !moves) {
        return Locations { derived_data, app: own_app, common: None };
    }
    let common = git_common_dir(&project);
    let shared = cache_root().join(cache_key(&project, &common));
    let app = if moves {
        eprintln!(
            "NOTE app.derived_data uses legacy build/fast-ui-dd; remove derived_data/app_path to use the shared DerivedData cache by default"
        );
        own_app.and_then(|p| p.strip_prefix(&legacy).ok().map(|rest| shared.join(rest)))
    } else {
        own_app
    };
    Locations { derived_data: shared, app, common: Some(common) }
}

fn bundle_id(app: &Path) -> Option<String> {
    let info = plist::Value::from_file(app.join("Info.plist")).ok()?;
    Some(info.as_dictionary()?.get("CFBundleIdentifier")?.as_string()?.to_owned())
}

/// The newest build of the app there.
fn built_app(derived_data: &Path, bundle: &str, configuration: Option<&str>) -> Option<PathBuf> {
    let products = derived_data.join("Build/Products");
    let mut roots: BTreeSet<PathBuf> = std::fs::read_dir(&products)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with("-iphonesimulator"))
        .collect();
    roots.extend(configuration.map(|c| products.join(format!("{c}-iphonesimulator"))));
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for root in roots {
        walk(&root, &mut |path| {
            let is_app = path.extension().is_some_and(|e| e == "app") && bundle_id(path).as_deref() == Some(bundle);
            if let Some(time) = is_app.then(|| path.metadata().and_then(|m| m.modified()).ok()).flatten()
                && newest.as_ref().is_none_or(|(t, _)| time > *t)
            {
                newest = Some((time, path.to_owned()));
            }
        });
    }
    newest.map(|(_, path)| path)
}

fn verify(app: &Path, bundle: &str) -> Result<()> {
    if !app.join("Info.plist").exists() {
        return Err(format!("invalid app bundle: {}", app.display()));
    }
    match bundle_id(app) {
        Some(id) if id == bundle => Ok(()),
        id => Err(format!("bundle mismatch: expected {bundle}, found {}", id.as_deref().unwrap_or("None"))),
    }
}

// MARK: - Freshness

fn inputs(app: &Value, base: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    let mut keep = |p: &Path| {
        let suffix = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if SOURCES.contains(&suffix.as_str()) && p.is_file() {
            files.insert(p.to_owned());
        }
    };
    for root in app["build_inputs"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let root = path_of(root, base);
        if root.is_file() {
            keep(&root);
        } else {
            walk(&root, &mut keep);
        }
    }
    files
}

/// What the app was built from. Not the Simulator: one build serves them all.
fn fingerprint(app: &Value, base: &Path) -> String {
    let settings = json!({
        "project": app["project"], "scheme": app["scheme"], "configuration": app["configuration"], "bundle_id": app["bundle_id"],
        "app_path": app["app_path"],
    });
    let mut sha = proc::Sha256::new();
    sha.update(proc::ascii(&proc::dumps(&settings)).as_bytes());
    let mut files: Vec<String> = inputs(app, base).iter().map(|p| p.to_string_lossy().into_owned()).collect();
    files.sort();
    for file in files {
        let Ok(about) = std::fs::metadata(&file) else { continue };
        let time = i128::from(about.mtime()) * 1_000_000_000 + i128::from(about.mtime_nsec());
        sha.update(format!("{file}\0{}\0{time}\n", about.len()).as_bytes());
    }
    sha.hex()
}

fn read_fingerprint(path: &Path) -> Option<String> {
    let state: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    state["fingerprint"].as_str().map(str::to_owned)
}

/// The parts of an app that change with every build. `None`: it cannot be read.
fn digest(app: &Path) -> Option<String> {
    let info = plist::Value::from_file(app.join("Info.plist")).ok()?;
    let program = info.as_dictionary()?.get("CFBundleExecutable")?.as_string()?.to_owned();
    if !app.join(&program).is_file() {
        return None;
    }
    // The code, the Debug library Xcode puts it in, and the list of resources a signature has.
    let mut parts = vec![program.clone(), format!("{program}.debug.dylib"), "_CodeSignature/CodeResources".into()];
    if !app.join(&parts[2]).is_file() {
        parts.clear();
        walk(app, &mut |p| {
            if let Ok(inner) = p.strip_prefix(app).map(|r| r.to_string_lossy().into_owned())
                && p.is_file()
            {
                parts.push(inner);
            }
        });
        parts.sort();
    }
    let mut sha = proc::Sha256::new();
    for part in parts.iter().filter(|p| app.join(p).is_file()) {
        sha.update(part.as_bytes());
        sha.update(&std::fs::read(app.join(part)).ok()?);
    }
    Some(sha.hex())
}

#[derive(Debug, PartialEq)]
pub(super) enum Installed {
    New,
    Updated,
}

/// Installs the app unless the Simulator has this very build; its data stays.
pub(super) fn install_if_changed(udid: &str, bundle: &str, app: &Path) -> Result<Option<Installed>> {
    let found = proc::run(&["xcrun", "simctl", "get_app_container", udid, bundle, "app"])?;
    let container = if found.code == 0 { found.out.trim() } else { "" };
    if !container.is_empty() && digest(app).is_some_and(|d| digest(Path::new(container)) == Some(d)) {
        return Ok(None);
    }
    proc::command(&["xcrun", "simctl", "install", udid, &app.to_string_lossy()])?;
    Ok(Some(if container.is_empty() { Installed::New } else { Installed::Updated }))
}

// MARK: - Lint

fn project_files(project: &Path) -> Vec<PathBuf> {
    let inside = |p: PathBuf| Some(p.join("project.pbxproj")).filter(|f| f.exists());
    if project.extension().is_some_and(|e| e == "xcodeproj") {
        return inside(project.to_owned()).into_iter().collect();
    }
    let contents = std::fs::read(project.join("contents.xcworkspacedata")).unwrap_or_default();
    let beside = project.parent().unwrap_or(project);
    re(r#"location = "(?:group|container|absolute):([^"]+\.xcodeproj)""#)
        .captures_iter(&String::from_utf8_lossy(&contents))
        .filter_map(|c| inside(beside.join(&c[1])))
        .collect()
}

fn pbx_string(body: &str, key: &str) -> String {
    let Some(found) = re(&format!(r#"{key} = (?:"((?:[^"\\]|\\.)*)"|([^;\s]+));"#)).captures(body) else {
        return String::new();
    };
    if let Some(bare) = found.get(2) {
        return bare.as_str().to_owned();
    }
    let mut text = String::new();
    let mut chars = found[1].chars();
    while let Some(c) = chars.next() {
        text.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some(other) => other,
                None => break,
            },
            _ => c,
        });
    }
    text
}

#[derive(Debug, Default, PartialEq)]
struct Lint {
    /// "none", "shimmed" (every phase finds the stand-in) or "not-shimmable" (one finds SwiftLint its own way).
    state: &'static str,
    detail: Vec<String>,
    phases: Vec<String>,
}

/// A PATH that puts its own folder ahead of what it was.
fn prepends_path(code: &str) -> bool {
    let same = re(r#"^["']?\$\{?PATH\b"#);
    re(r"\bPATH=").find_iter(code).any(|m| !same.is_match(&code[m.end()..]))
}

fn lint(project: &Path) -> Lint {
    let (mut shimmed, mut blocked, mut phases) = (Vec::new(), Vec::new(), Vec::new());
    for file in project_files(project) {
        let text = String::from_utf8_lossy(&std::fs::read(&file).unwrap_or_default()).into_owned();
        if re(r"SwiftLint(?:BuildTool)?Plugin").is_match(&text) {
            let name = file.parent().and_then(Path::file_stem).unwrap_or_default().to_string_lossy();
            blocked.push(format!("{name}: SwiftLint build-tool plugin"));
        }
        for phase in SCRIPT_PHASE.captures_iter(&text) {
            let or = |key: &str, default: &str| {
                Some(pbx_string(&phase[1], key)).filter(|s| !s.is_empty()).unwrap_or(default.into())
            };
            let script = pbx_string(&phase[1], "shellScript");
            let name = or("name", "Run Script");
            if SWIFTLINT.is_match(&script) {
                phases.push(name.clone());
            }
            let code: Vec<&str> = script.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
            let code = code.join("\n");
            if !SWIFTLINT.is_match(&code) {
                continue;
            }
            if let Some(by_path) = re(r#"[^\s;&|"'`]*/swiftlint\b"#).find(&code) {
                blocked.push(format!("'{name}': runs {} by path", by_path.as_str()));
            } else if re(r"\bmint\s+run\b").is_match(&code) {
                blocked.push(format!("'{name}': runs swiftlint through mint"));
            } else if prepends_path(&code) && !FUNCTION_SHELLS.contains(&or("shellPath", "/bin/sh").as_str()) {
                blocked
                    .push(format!("'{name}': prepends to PATH before swiftlint in a shell that imports no functions"));
            } else {
                shimmed.push(name);
            }
        }
    }
    let (state, detail) = match (blocked.is_empty(), shimmed.is_empty()) {
        (false, _) => ("not-shimmable", blocked),
        (true, false) => ("shimmed", shimmed),
        (true, true) => ("none", Vec::new()),
    };
    Lint { state, detail, phases }
}

/// The environment in which a build's run-script phases find no SwiftLint.
fn lint_skip_env(dir: &Path, path: &str) -> Result<Vec<(String, String)>> {
    std::fs::create_dir_all(dir).map_err(|e| failed(dir, e))?;
    let shim = dir.join("swiftlint");
    if std::fs::read_to_string(&shim).ok().as_deref() != Some(SHIM) {
        // Another run may be running the old one.
        let partial = dir.join(format!(".swiftlint-{}", std::process::id()));
        std::fs::write(&partial, SHIM)
            .and_then(|()| std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)))
            .and_then(|()| std::fs::rename(&partial, &shim))
            .map_err(|e| failed(&shim, e))?;
    }
    Ok(vec![
        ("PATH".into(), format!("{}:{path}", dir.display())),
        ("BASH_FUNC_swiftlint%%".into(), SHIM_FUNCTION.into()),
    ])
}

fn skips_lint(app: &Value, set: Option<&str>) -> bool {
    match set {
        Some(v) => !["0", "false", "no", ""].contains(&v),
        None => app.get("skip_lint").is_none_or(proc::truthy),
    }
}

/// Names the step that failed and its first error: the log's last lines say neither.
fn build_failure(output: &str, lint_state: &str, phases: &[String]) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut steps: Vec<String> = Vec::new();
    if let Some(start) = lines.iter().position(|l| l.contains("The following build commands failed:")) {
        let phase = re(r"^PhaseScriptExecution (.+?) /");
        for line in lines[start + 1..].iter().map(|l| l.trim()) {
            if line.is_empty() || line.starts_with('(') && line.contains("failure") {
                break;
            }
            steps.push(match phase.captures(line) {
                Some(c) => format!("run-script phase '{}'", c[1].replace("\\ ", " ")),
                None => line.split(" /").next().unwrap_or(line).to_owned(),
            });
        }
    }
    let is_error = re(r"(^|: )error: ");
    let errors = lines.iter().filter(|l| is_error.is_match(l) && !l.contains("The following build commands failed"));
    let errors: Vec<&str> = errors.map(|l| l.trim()).collect();
    let script = "error: Command PhaseScriptExecution failed";
    let mut own: Vec<&str> = errors.iter().copied().filter(|e| !e.starts_with(script)).collect();
    if own.is_empty() {
        own = errors;
    }
    // `-quiet` drops the list of what failed; SwiftLint's own lines still tell.
    let violation = re(r"Violation: .*\(\w+\)$");
    let serious = re(r"Done linting! Found \d+ violations?, (\d+) serious")
        .captures(output)
        .is_some_and(|c| c[1].parse() != Ok(0));
    if steps.is_empty() && (serious || own.iter().any(|e| violation.is_match(e))) {
        let names: Vec<String> = phases.iter().map(|p| proc::quoted(p)).collect();
        steps.push(if names.is_empty() {
            "SwiftLint".into()
        } else {
            format!("SwiftLint (run-script phase {})", names.join(", "))
        });
    }
    let linted =
        steps.iter().map(String::as_str).chain(own.iter().copied()).any(|s| s.to_lowercase().contains("swiftlint"));
    let mut parts = vec!["build failed".to_owned()];
    if !steps.is_empty() {
        let mut once: Vec<String> = Vec::new();
        for s in steps {
            if !once.contains(&s) {
                once.push(s);
            }
        }
        parts.push(format!("in {}", once.join(", ")));
    }
    match own.first() {
        Some(first) => {
            let more = if own.len() > 1 { format!(" (+{} more)", own.len() - 1) } else { String::new() };
            parts.push(format!("first error: {}{more}", first.chars().take(300).collect::<String>()));
        }
        None => {
            let last: Vec<&str> = lines[lines.len().saturating_sub(6)..].iter().map(|l| l.trim()).collect();
            parts.push(format!("| {}", last.join(" | ")));
        }
    }
    if linted {
        parts.push(
            if lint_state == "not-shimmable" {
                "hint: the lint phase calls swiftlint by path or prepends to PATH, so skip_lint cannot bypass it; fix the violation or make the phase call plain `swiftlint`"
            } else {
                "hint: remove \"skip_lint\": false / FAST_UI_SKIP_LINT=0 to skip SwiftLint in test builds"
            }
            .into(),
        );
    }
    parts.join(" ")
}

// MARK: - Building

/// One xcodebuild at a time in a DerivedData: the lock goes with the file.
fn lock(derived_data: &Path, common: Option<&Path>) -> Result<File> {
    std::fs::create_dir_all(derived_data).map_err(|e| failed(derived_data, e))?;
    let path = derived_data.join(".fastui-build.lock");
    let file = File::create(&path).map_err(|e| failed(&path, e))?;
    file.lock().map_err(|e| failed(&path, e))?;
    if let Some(common) = common {
        write_metadata(derived_data, common)?;
    }
    Ok(file)
}

/// What `anytap clean` reads: whose cache this is, and when it was last used.
fn write_metadata(derived_data: &Path, common: &Path) -> Result<()> {
    let target = derived_data.join(METADATA);
    let partial = derived_data.join(format!("{METADATA}.tmp-{}", std::process::id()));
    let about = json!({
        "common_dir": common, "repo_key": derived_data.file_name().unwrap_or_default().to_string_lossy(),
        "last_used": super::run::now("+%Y-%m-%dT%H:%M:%S"),
    });
    std::fs::write(&partial, format!("{about:#}\n"))
        .and_then(|()| std::fs::rename(&partial, &target))
        .map_err(|e| failed(&target, e))
}

/// Boots the Simulator and has the app ready: where it is, and whether it was built.
pub(super) fn prepare(sim: &mut Sim, app: &Value, base: &Path, reuse: bool) -> Result<(Option<PathBuf>, bool)> {
    sim.ensure_booted()?;
    let bundle = || required_text(app, "bundle_id", "app");
    if app.get("prebuilt").is_some_and(proc::truthy) {
        // A system app, or one Xcode installed.
        let Some(path) = set(app, "app_path").map(|p| path_of(p, base)) else { return Ok((None, false)) };
        verify(&path, &bundle()?)?;
        return Ok((Some(path), false));
    }
    let bundle = bundle()?;
    let at = locations(app, base);
    let found = at.app.clone().or_else(|| built_app(&at.derived_data, &bundle, set(app, "configuration")));
    if reuse {
        let found = found.ok_or_else(|| format!("no cached app for {bundle} under {}", at.derived_data.display()))?;
        if let Some(common) = &at.common {
            write_metadata(&at.derived_data, common)?;
        }
        verify(&found, &bundle)?;
        return Ok((Some(found), false));
    }
    let _lock = lock(&at.derived_data, at.common.as_deref())?;
    build(app, base, &sim.udid, found, &at.derived_data, &bundle).map(|(path, built)| (Some(path), built))
}

fn build(
    app: &Value,
    base: &Path,
    udid: &str,
    found: Option<PathBuf>,
    derived_data: &Path,
    bundle: &str,
) -> Result<(PathBuf, bool)> {
    let state = derived_data.join(".fastui-build-state.json");
    let before = fingerprint(app, base);
    // Without build_inputs an edit cannot be seen: xcodebuild's own check decides.
    let tracked = !inputs(app, base).is_empty();
    if let Some(path) =
        found.as_ref().filter(|p| tracked && p.exists() && read_fingerprint(&state).as_ref() == Some(&before))
    {
        verify(path, bundle)?;
        return Ok((path.clone(), false));
    }
    let project = path_of(&required_text(app, "project", "app")?, base);
    let flag = if project.extension().is_some_and(|e| e == "xcworkspace") { "-workspace" } else { "-project" };
    let scheme = required_text(app, "scheme", "app")?;
    let mut args = proc::words(&["xcodebuild", "build", flag, &project.to_string_lossy(), "-scheme", &scheme]);
    if let Some(configuration) = set(app, "configuration") {
        args.extend(proc::words(&["-configuration", configuration]));
    }
    args.extend(proc::words(&[
        "-destination",
        &format!("platform=iOS Simulator,id={udid}"),
        "-derivedDataPath",
        &derived_data.to_string_lossy(),
        "-skipPackagePluginValidation",
        "-disableAutomaticPackageResolution",
        "COMPILER_INDEX_STORE_ENABLE=NO",
        "ONLY_ACTIVE_ARCH=YES",
        "-quiet",
    ]));
    let mut lint = lint(&project);
    let mut options =
        proc::Options { timeout: Some(app.get("build_timeout").map_or(Ok(300.0), proc::float)?), ..Default::default() };
    if skips_lint(app, std::env::var("FAST_UI_SKIP_LINT").ok().as_deref()) {
        options.env =
            lint_skip_env(&crate::cli::cache().join("helpers/shims"), &std::env::var("PATH").unwrap_or_default())?;
    } else if lint.state != "none" {
        lint.state = "on";
    }
    if lint.state != "none" {
        let detail = if lint.detail.is_empty() { String::new() } else { format!(" ({})", lint.detail.join("; ")) };
        eprintln!("lint={}{detail}", lint.state);
    }
    let result = proc::run_with(&args, options)?;
    if result.code != 0 {
        let output = format!("{}\n{}", result.out, result.err);
        let log = derived_data.join(".fastui-build.log");
        std::fs::write(&log, &output).map_err(|e| failed(&log, e))?;
        return Err(format!("{} log={}", build_failure(&output, lint.state, &lint.phases), log.display()));
    }
    let built = found.or_else(|| built_app(derived_data, bundle, set(app, "configuration"))).ok_or_else(|| {
        let products = derived_data.join("Build/Products");
        format!("build succeeded but no .app with bundle id {bundle} was found under {}", products.display())
    })?;
    verify(&built, bundle)?;
    // An edit during the build is not in it.
    if fingerprint(app, base) == before {
        let about = json!({"fingerprint": before, "updated_at": super::run::now("+%Y-%m-%dT%H:%M:%S")});
        std::fs::write(&state, format!("{about:#}\n")).map_err(|e| failed(&state, e))?;
    }
    Ok((built, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty folder of this test's own.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("anytap-build-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn info(app: &Path, bundle: &str) {
        std::fs::create_dir_all(app).unwrap();
        let about = plist::Dictionary::from_iter([
            ("CFBundleIdentifier", plist::Value::from(bundle)),
            ("CFBundleExecutable", plist::Value::from("Demo")),
        ]);
        plist::Value::Dictionary(about).to_file_xml(app.join("Info.plist")).unwrap();
        put(&app.join("Demo"), "stub");
    }

    #[test]
    fn a_fingerprint_follows_the_sources_not_the_simulator() {
        let dir = folder("fingerprint");
        put(&dir.join("Sources/A.swift"), "let a = 1\n");
        put(&dir.join("Sources/notes.txt"), "x");
        let app = |sim: &str| json!({"project": "App.xcodeproj", "scheme": "é", "simulator": sim, "build_inputs": ["Sources"]});
        let first = fingerprint(&app("A"), &dir);
        assert_eq!(first, fingerprint(&app("B"), &dir));
        put(&dir.join("Sources/notes.txt"), "longer");
        assert_eq!(first, fingerprint(&app("A"), &dir));
        put(&dir.join("Sources/A.swift"), "let a = 12\n");
        assert_ne!(first, fingerprint(&app("A"), &dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worktrees_share_a_cache_and_old_paths_move_to_it() {
        let dir = folder("cache");
        let answer = dir.join("Repo/.git").to_string_lossy().into_owned();
        proc::tests::fake(move |_| Ok(proc::Output { out: answer.clone(), ..Default::default() }));
        let of = |app: Value| locations(&app, &dir);
        let (a, b) = (of(json!({"project_root": "one"})), of(json!({"project_root": "two"})));
        assert_eq!(a, b);
        assert!(a.derived_data.file_name().unwrap().to_string_lossy().starts_with("Repo-") && a.common.is_some());
        let old = of(json!({"project_root": "one", "app_path": "one/build/fast-ui-dd/Build/X.app"}));
        assert_eq!((old.app, old.derived_data), (Some(a.derived_data.join("Build/X.app")), a.derived_data.clone()));
        let old = of(json!({"project_root": "one", "derived_data": "one/build/fast-ui-dd"}));
        assert_eq!((old.app, old.derived_data), (None, a.derived_data));
        let own = of(json!({"project_root": "one", "derived_data": "dd"}));
        assert_eq!(own, Locations { derived_data: dir.join("dd"), app: None, common: None });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_built_app_is_found_by_its_bundle_id() {
        let dir = folder("found");
        let products = dir.join("Build/Products/Debug-iphonesimulator");
        info(&products.join("Other.app"), "com.example.other");
        info(&products.join("Demo.app"), "com.example.demo");
        assert_eq!(built_app(&dir, "com.example.demo", Some("Debug")), Some(products.join("Demo.app")));
        assert_eq!(built_app(&dir, "com.example.none", None), None);
        assert!(
            verify(&products.join("Other.app"), "com.example.demo").unwrap_err().contains("found com.example.other")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unchanged_sources_reuse_the_app_and_unknown_ones_build() {
        let dir = folder("reuse");
        put(&dir.join("Sources/A.swift"), "x");
        info(&dir.join("Demo.app"), "a.b");
        let app = json!({"project": "App.xcodeproj", "scheme": "S", "build_inputs": ["Sources"]});
        let once = |app: &Value| build(app, &dir, "SIM", Some(dir.join("Demo.app")), &dir, "a.b").unwrap().1;
        proc::tests::fake(|_| Ok(proc::Output::default()));
        assert_eq!((once(&app), once(&app)), (true, false));
        let unknown = json!({"project": "App.xcodeproj", "scheme": "S"});
        assert!(once(&unknown) && once(&unknown));
        proc::tests::fake(|_| {
            Ok(proc::Output { code: 65, out: "A.swift:1:1: error: no\n".into(), ..Default::default() })
        });
        let failed = build(&unknown, &dir, "SIM", None, &dir, "a.b").unwrap_err();
        assert!(failed.starts_with("build failed first error: A.swift:1:1: error: no log="), "{failed}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_another_build_is_installed() {
        let dir = folder("install");
        let make = |name: &str, code: &str, resources: Option<&str>| {
            let app = dir.join(name).join("Demo.app");
            info(&app, "a.b");
            put(&app.join("Demo.debug.dylib"), code);
            match resources {
                Some(list) => put(&app.join("_CodeSignature/CodeResources"), list),
                None => put(&app.join("cards.json"), "[1]"),
            }
            app
        };
        let install = |app: &Path, container: &Path, code| {
            let out = container.to_string_lossy().into_owned();
            proc::tests::fake(move |a| {
                let asked = a[2] == "get_app_container";
                Ok(proc::Output {
                    code: if asked { code } else { 0 },
                    out: if asked { out.clone() } else { String::new() },
                    ..Default::default()
                })
            });
            install_if_changed("SIM", "a.b", app).unwrap()
        };
        let built = make("built", "v2", Some("r"));
        assert_eq!(install(&built, &make("same", "v2", Some("r")), 0), None);
        assert_eq!(install(&built, &make("code", "v1", Some("r")), 0), Some(Installed::Updated));
        assert_eq!(install(&built, &make("assets", "v2", Some("old")), 0), Some(Installed::Updated));
        assert_eq!(install(&built, &dir.join("gone.app"), 0), Some(Installed::Updated));
        assert_eq!(install(&built, &dir.join("gone.app"), 2), Some(Installed::New));
        let (a, b) = (make("unsigned", "v1", None), make("unsigned2", "v1", None));
        assert_eq!(install(&a, &b, 0), None);
        put(&a.join("cards.json"), "[2]");
        assert_eq!(install(&a, &b, 0), Some(Installed::Updated));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn report(script: &str, shell: &str) -> Lint {
        let dir = folder(&format!("lint-{}", script.len() + shell.len()));
        let escaped = script.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
        let text = format!(
            "\t\tAA /* x */ = {{\n\t\t\tisa = PBXShellScriptBuildPhase;\n\t\t\tname = SwiftLint;{shell}\n\t\t\tshellScript = \"{escaped}\";\n\t\t}};\n"
        );
        put(&dir.join("App.xcodeproj/project.pbxproj"), &text);
        let found = lint(&dir.join("App.xcodeproj"));
        std::fs::remove_dir_all(dir).unwrap();
        found
    }

    #[test]
    fn a_lint_phase_is_skipped_when_it_can_be() {
        assert_eq!(report("if which swiftlint >/dev/null; then\n  swiftlint\nfi\n", "").detail, ["SwiftLint"]);
        let prepends = "export PATH=\"/opt/homebrew/bin:$PATH\"\nswiftlint\n";
        assert_eq!(report(prepends, "").state, "shimmed");
        let zsh = report(prepends, "\n\t\t\tshellPath = /bin/zsh;");
        assert_eq!(zsh.state, "not-shimmable");
        assert!(zsh.detail[0].contains("prepends to PATH"));
        assert_eq!(report("export PATH=\"$PATH:/x\"\nswiftlint\n", "\n\t\t\tshellPath = /bin/zsh;").state, "shimmed");
        assert!(report("\"${PODS_ROOT}/SwiftLint/swiftlint\"\n", "").detail[0].contains("by path"));
        assert_eq!(report("echo hi\n", "").state, "none");
        assert_eq!(report("# swiftlint\necho\n", "").state, "none");
        assert!(skips_lint(&json!({}), None) && !skips_lint(&json!({"skip_lint": false}), None));
        assert!(!skips_lint(&json!({"skip_lint": true}), Some("0")));
    }

    #[test]
    fn the_stand_in_wins_over_a_real_swiftlint() {
        let dir = folder("shim");
        let real = dir.join("real/swiftlint");
        put(&real, "#!/bin/sh\necho REAL; exit 2\n");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = format!(
            "export PATH=\"{}:$PATH\"\nif which swiftlint >/dev/null; then swiftlint; fi",
            dir.join("real").display()
        );
        let mut args = proc::words(&["/usr/bin/env", "-i"]);
        args.extend(
            lint_skip_env(&dir.join("shims"), "/usr/bin:/bin").unwrap().into_iter().map(|(k, v)| format!("{k}={v}")),
        );
        args.extend(proc::words(&["/bin/sh", "-c", &script]));
        let ran = proc::run_with(&args, Default::default()).unwrap();
        assert!(ran.code == 0 && ran.out.contains("swiftlint skipped"), "{ran:?}");
        assert!(proc::run(&[&dir.join("shims/swiftlint").to_string_lossy()]).unwrap().out.contains("skipped"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_build_says_where() {
        let lint = "A.swift:3:1: error: Line Length Violation: too long (line_length)\n** BUILD FAILED **\n";
        let said = build_failure(lint, "on", &["SwiftLint".into()]);
        assert!(
            said.starts_with(
                "build failed in SwiftLint (run-script phase 'SwiftLint') first error: A.swift:3:1: error: Line"
            ),
            "{said}"
        );
        assert!(said.contains("FAST_UI_SKIP_LINT=0"));
        let listed = "x: error: bad\nThe following build commands failed:\n\tPhaseScriptExecution Run\\ It /a/b (x)\n\tSwiftCompile normal /c\n(2 failures)\n";
        assert_eq!(
            build_failure(listed, "none", &[]),
            "build failed in run-script phase 'Run It', SwiftCompile normal first error: x: error: bad"
        );
        assert_eq!(build_failure("a\nb\n", "none", &[]), "build failed | a | b");
    }
}
