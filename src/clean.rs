//! Deletes the caches and build output that Simulator and iPhone runs leave on the Mac; lists them without --yes.
//! What a running flow or runner uses stays, and evidence on the Desktop is never touched.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use serde_json::Value;

use crate::cli::{expanded, home};
use crate::options::{self, matching, resolved};
use crate::phone::Result;

/// A folder per flow.
const RUN_ROOTS: [&str; 2] = ["build/fast-ui", "build/fast-device"];
const BUILD_DIRS: [&str; 2] = ["build/fast-ui-dd", "build/fast-device-tests"];
const DD_METADATA: &str = ".fastui-repo.json";
const DD_LOCK: &str = ".fastui-build.lock";

/// Where everything is.
struct Places {
    locks: PathBuf,
    app_logs: PathBuf,
    maps: PathBuf,
    device: PathBuf,
    helpers: PathBuf,
    derived_data: PathBuf,
    temporary: PathBuf,
    /// An iPhone runner is running.
    serving: bool,
}

impl Places {
    fn here() -> Self {
        let caches = home().join("Library/Caches/anytap");
        let place = |name: &str, default: &str| {
            let own = std::env::var(name).ok().filter(|v| !v.is_empty());
            own.map_or_else(|| caches.join(default), |v| expanded(&v))
        };
        let serving = Command::new("pgrep").args(["-f", "test-without-building.*(serve|run)-"]).output();
        Self {
            locks: place("FAST_UI_LOCK_DIR", "sim/locks"),
            app_logs: place("FAST_UI_APP_LOG_DIR", "sim/app-log"),
            maps: crate::uimap::map_dir(),
            device: place("FAST_DEVICE_CACHE", "runner"),
            helpers: caches.join("helpers"),
            derived_data: resolved(&place("ANYTAP_DERIVED_DATA_ROOT", "dd")),
            temporary: std::env::temp_dir(),
            serving: serving.is_ok_and(|o| o.status.success()),
        }
    }
}

fn size_of(path: &Path) -> u64 {
    let Ok(m) = path.symlink_metadata() else { return 0 };
    if m.is_dir() { matching(path, "", "").iter().map(|p| size_of(p)).sum() } else { m.len() }
}

fn human(size: u64) -> String {
    let mut value = size as f64;
    for unit in ["K", "M", "G"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        if value < 1024.0 || unit == "G" {
            return format!("{value:.1}{unit}");
        }
    }
    format!("{size}B")
}

/// A running flow has this lock.
fn held(lock: &Path) -> bool {
    let file: std::io::Result<File> = OpenOptions::new().append(true).create(true).open(lock);
    file.is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}

/// The lock of a killed run, with the changes the next one undoes.
fn dirty(lock: &Path) -> bool {
    let text = std::fs::read_to_string(lock).unwrap_or_default();
    let last: Option<Value> = text.trim().lines().last().and_then(|l| serde_json::from_str(l).ok());
    last.is_some_and(|v| v["dirty"] == 1 || v["dirty"] == true)
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    matching(dir, "", "").into_iter().filter(|p| p.is_dir()).collect()
}

/// `home@dark` is a variant of `home`.
fn task_of(folder: &Path) -> String {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    name.split('@').next().unwrap_or_default().to_owned()
}

fn task_folders(project: &Path) -> Vec<PathBuf> {
    RUN_ROOTS.iter().flat_map(|root| folders(&project.join(root))).collect()
}

/// The task of the latest run.
fn current_task(project: &Path) -> Option<String> {
    let mut latest: Option<(SystemTime, String)> = None;
    for folder in task_folders(project) {
        for run in matching(&folder, "", "") {
            let Ok(at) = std::fs::metadata(run).and_then(|m| m.modified()) else { continue };
            if latest.as_ref().is_none_or(|(l, _)| at > *l) {
                latest = Some((at, task_of(&folder)));
            }
        }
    }
    latest.map(|(_, task)| task)
}

#[derive(Default)]
struct Found {
    remove: Vec<PathBuf>,
    /// With the reason.
    skipped: Vec<String>,
    /// Shared DerivedData: the repos and their size.
    repos: usize,
    size: u64,
}

impl Found {
    fn skip(&mut self, path: &Path, why: impl std::fmt::Display) {
        self.skipped.push(format!("{} ({why})", path.display()));
    }
}

/// The shared DerivedData of repos that are gone, then the longest unused above `max_gb`.
fn shared_dd(p: &Places, max_gb: Option<f64>, found: &mut Found) {
    let (mut live, mut left) = (Vec::new(), 0);
    for path in folders(&p.derived_data) {
        let size = size_of(&path);
        found.repos += 1;
        found.size += size;
        let metadata = path.join(DD_METADATA);
        let repo = std::fs::read(&metadata).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        match repo.as_ref().and_then(|r| r["common_dir"].as_str()) {
            None => found.skip(&path, "shared DerivedData has no repo metadata"),
            Some(dir) if Path::new(dir).exists() => {
                left += size;
                let used = std::fs::metadata(&metadata).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                live.push((used, size, path));
            }
            Some(_) if held(&path.join(DD_LOCK)) => found.skip(&path, "its build lock is held"),
            Some(_) => found.remove.push(path),
        }
    }
    let Some(max_gb) = max_gb else { return };
    let cap = (max_gb * 1024f64.powi(3)) as u64;
    live.sort();
    for (_, size, path) in live {
        if left <= cap {
            break;
        }
        if held(&path.join(DD_LOCK)) {
            found.skip(&path, "LRU candidate but its build lock is held");
            continue;
        }
        left -= size;
        found.remove.push(path);
    }
}

fn targets(p: &Places, project: Option<&Path>, maps: bool, max_gb: Option<f64>) -> Found {
    let mut found = Found::default();
    let locks = matching(&p.locks, "", ".lock");
    let busy: Vec<String> = locks.iter().filter(|l| held(l)).map(|l| stem(l)).collect();
    for lock in locks {
        let name = stem(&lock);
        if busy.contains(&name) {
            found.skip(&lock, format!("a flow is running on {name}"));
        } else if dirty(&lock) {
            found.skip(&lock, format!("a killed run left {name} changed; the next run there repairs it"));
        } else {
            found.remove.push(lock);
        }
    }
    for log in matching(&p.app_logs, "", ".log") {
        let name = stem(&log);
        if busy.contains(&name) {
            found.skip(&log, format!("a flow is running on {name}; its app log is being written"));
        } else {
            found.remove.push(log);
        }
    }
    if p.device.exists() && p.serving {
        found.skip(&p.device, "an iPhone runner is serving: `anytap runner stop --device <d>` first");
    } else if p.device.exists() {
        found.remove.push(p.device.clone());
    }
    if p.helpers.is_file() {
        found.remove.push(p.helpers.clone());
    }
    found.remove.extend(matching(&p.helpers, "", "").into_iter().filter(|c| !c.ends_with("dd") && resolved(c) != p.derived_data));
    shared_dd(p, max_gb, &mut found);
    found.remove.extend(matching(&p.temporary, "fast-ui-session-", ""));
    if maps && p.maps.exists() {
        found.remove.push(p.maps.clone());
    }
    for name in RUN_ROOTS.iter().chain(&BUILD_DIRS) {
        let Some(path) = project.map(|p| p.join(name)).filter(|p| p.exists()) else { continue };
        if !busy.is_empty() && RUN_ROOTS.contains(name) {
            found.skip(&path, "a flow is running; its run folder is being written");
        } else {
            found.remove.push(path);
        }
    }
    found
}

/// The run folders of `task`, or of every other one.
fn task_targets(p: &Places, project: &Path, current: bool, task: &str) -> Found {
    let mut found = Found::default();
    let of_scope = |f: &PathBuf| (task_of(f) == task) == current;
    // The flow that is running is most likely this task's.
    let running = current && matching(&p.locks, "", ".lock").iter().any(|l| held(l));
    for path in task_folders(project).into_iter().filter(of_scope) {
        if running {
            found.skip(&path, "a flow is running; its run folder may be being written");
        } else {
            found.remove.push(path);
        }
    }
    found
}

fn delete(path: &Path) -> Result<()> {
    let Ok(m) = path.symlink_metadata() else { return Ok(()) };
    if m.is_dir() {
        let _ = std::fs::remove_dir_all(path);
        return Ok(());
    }
    std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// An answer of someone at a terminal.
fn answer(question: &str) -> String {
    use std::io::Write;
    print!("{question}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_lowercase()
}

fn ask_scope(project: &Path, task: Option<&str>) -> Option<&'static str> {
    let task = task.map(str::to_owned).or_else(|| current_task(project)).unwrap_or("?".into());
    println!("Clean what in {}?", project.display());
    println!("  1) the current task's runs ({task})");
    println!("  2) the runs of every task but {task} (builds stay)");
    println!("  3) everything: all runs, the test builds and the tools' caches");
    match answer("1/2/3 (anything else cancels): ").as_str() {
        "1" => Some("current"),
        "2" => Some("others"),
        "3" => Some("all"),
        _ => None,
    }
}

#[derive(Default)]
struct Request<'a> {
    yes: bool,
    maps: bool,
    project: Option<&'a Path>,
    scope: Option<&'a str>,
    task: Option<&'a str>,
    max_gb: Option<f64>,
    /// Someone at a terminal answers.
    terminal: bool,
}

/// What was done, a line each.
fn clean(p: &Places, r: &Request) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut yes = r.yes;
    let asked = r.project.filter(|_| r.scope.is_none() && r.terminal);
    let scope = match asked {
        Some(project) => match ask_scope(project, r.task) {
            Some(scope) => scope,
            None => return Ok(out),
        },
        None => r.scope.unwrap_or("all"),
    };
    let found = if scope == "all" {
        targets(p, r.project, r.maps, r.max_gb)
    } else {
        let project = r.project.ok_or(format!("--scope {scope} needs --project <root>"))?;
        let none = || format!("no runs under {}/build/fast-ui or build/fast-device", project.display());
        let task = r.task.map(str::to_owned).or_else(|| current_task(project)).ok_or_else(none)?;
        out.push(format!("TASK current={task}"));
        task_targets(p, project, scope == "current", &task)
    };
    if asked.is_some() && !yes && !found.remove.is_empty() {
        for path in &found.remove {
            println!("  {} {}", human(size_of(path)), path.display());
        }
        yes = ["y", "yes"].contains(&answer(&format!("Delete these {}? [y/N] ", found.remove.len())).as_str());
        if !yes {
            return Ok(vec!["CANCELLED".into()]);
        }
    }
    if scope == "all" {
        let cap = r.max_gb.map(|g| format!(" cap={g}G")).unwrap_or_default();
        out.push(format!("DD-CACHE repos={} size={} root={}{cap}", found.repos, human(found.size), p.derived_data.display()));
    }
    let mut total = 0;
    for path in &found.remove {
        let size = size_of(path);
        total += size;
        out.push(format!("{} {} {}", if yes { "DELETE" } else { "WOULD-DELETE" }, human(size), path.display()));
        if yes {
            delete(path)?;
        }
    }
    out.extend(found.skipped.iter().map(|s| format!("SKIP {s}")));
    let verb = if yes { "CLEANED" } else { "DRY-RUN" };
    let hint = if yes || found.remove.is_empty() { "" } else { " (add --yes to delete)" };
    out.push(format!("{verb} paths={} size={} skipped={}{hint}", found.remove.len(), human(total), found.skipped.len()));
    Ok(out)
}

const HELP: &str = "usage: anytap clean [-h] [--yes] [--project PROJECT] [--maps] [--scope {all,current,others}]
                    [--task TASK] [--max-dd-gb N]

Clear the caches and build output anytap simulator / anytap runner leave on the Mac (the tool
itself stays installed).

    anytap clean                      list what would go, with sizes (nothing is deleted)
    anytap clean --yes                delete it
    anytap clean --project <root>     also that project's runs and test builds (build/fast-ui,
                                     build/fast-ui-dd, build/fast-device-tests)
    anytap clean --maps --yes         also the screen maps (~/Library/Caches/anytap/map)
    anytap clean --max-dd-gb 20       list stale/LRU shared DerivedData above a 20 GB cap
    anytap clean --max-dd-gb 20 --yes delete those shared DerivedData repo caches
    anytap clean --project <root> --scope current [--task <name>] --yes
                                     only the runs of the current task (default: the latest run's)
    anytap clean --project <root> --scope others --yes
                                     the runs of every task but the current one; builds stay

A task is a flow: its runs sit in build/fast-ui/<task>/ (Simulator) and build/fast-device/<task>/
(iPhone); `home@dark` counts as `home`. Run in a terminal without --scope to pick from a menu.

Evidence filed on the Desktop is never touched. A simulator lock a running flow holds, and the
iPhone runner's cache while a runner is serving, are skipped and named.

options:
  -h, --help            show this help message and exit
  --yes                 Delete; without it only list
  --project PROJECT     Project root whose build/fast-ui and build/fast-device-tests go too
  --maps                Also the screen maps anytap map prints
  --scope {all,current,others}
                        all (default): everything; current: the current task's runs; others: every
                        other task's runs
  --task TASK           The current task (flow name); default: the task of the latest run
  --max-dd-gb N         Trim least-recently-used shared repo DerivedData until it is at most N GB";

pub fn main(args: &[String]) -> Result<i32> {
    let o = match options::parse(HELP, args, &["--project", "--scope", "--task", "--max-dd-gb"], &["--yes", "--maps"], 0) {
        Ok(o) => o,
        Err(code) => return Ok(code),
    };
    let scope = o.get("--scope");
    if let Some(s) = scope.filter(|s| !["all", "current", "others"].contains(s)) {
        return Ok(o.wrong(&format!("argument --scope: invalid choice: '{s}' (choose from 'all', 'current', 'others')")));
    }
    let max_gb = match o.number("--max-dd-gb", -1.0f64) {
        Ok(n) => o.has("--max-dd-gb").then_some(n),
        Err(code) => return Ok(code),
    };
    let project = o.get("--project").filter(|p| !p.is_empty()).map(|p| resolved(Path::new(p)));
    if let Some(p) = project.as_ref().filter(|p| !p.is_dir()) {
        return Err(format!("no such project root: {}", p.display()));
    }
    if max_gb.is_some_and(|g| g.is_nan() || g < 0.0) {
        return Ok(o.wrong("--max-dd-gb must be zero or greater"));
    }
    let request = Request {
        yes: o.has("--yes"),
        maps: o.has("--maps"),
        project: project.as_deref(),
        scope,
        task: o.get("--task").filter(|t| !t.is_empty()),
        max_gb,
        terminal: std::io::stdin().is_terminal(),
    };
    for line in clean(&Places::here(), &request)? {
        println!("{line}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Scratch;
    use serde_json::json;
    use std::time::Duration;

    fn places() -> (Scratch, Places) {
        let dir = Scratch::new(&std::env::temp_dir(), "anytap-clean").unwrap();
        let at = |name: &str| dir.0.join("Caches").join(name);
        let p = Places {
            locks: at("sim/locks"),
            app_logs: at("sim/app-log"),
            maps: at("map"),
            device: at("runner"),
            helpers: at("helpers"),
            derived_data: resolved(&at("dd")),
            temporary: dir.0.join("tmp"),
            serving: false,
        };
        (dir, p)
    }

    fn file(path: PathBuf, text: &str) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn aged(path: &Path, at: u64) {
        File::open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(at)).unwrap();
    }

    fn run(p: &Places, r: Request) -> String {
        clean(p, &r).unwrap().join("\n")
    }

    const YES: Request = Request { yes: true, maps: false, project: None, scope: None, task: None, max_gb: None, terminal: false };

    #[test]
    fn it_lists_until_yes() {
        let (_dir, p) = places();
        let runner = file(p.device.join("abc/signed"), "x");
        let session = file(p.temporary.join("fast-ui-session-SIM"), "p");
        let helper = file(p.helpers.join("frames-1"), "x");
        let map = file(p.maps.join("com.x.json"), "{}");
        let out = run(&p, Request::default());
        assert!(out.contains("WOULD-DELETE 1B ") && out.ends_with("DRY-RUN paths=3 size=3B skipped=0 (add --yes to delete)"), "{out}");
        assert!(runner.exists() && session.exists());
        assert!(run(&p, YES).ends_with("CLEANED paths=3 size=3B skipped=0"));
        assert!(!runner.exists() && !session.exists() && !helper.exists() && map.exists());
        run(&p, Request { maps: true, ..YES });
        assert!(!map.exists());
    }

    #[test]
    fn what_is_in_use_stays() {
        let (_dir, mut p) = places();
        p.serving = true;
        let runner = file(p.device.join("server-U.json"), "{}");
        let idle = file(p.locks.join("IDLE.lock"), "{\"dirty\": 0}\n");
        let changed = file(p.locks.join("DIRTY.lock"), "{\"dirty\": 1}\n");
        let busy = file(p.locks.join("BUSY.lock"), "");
        let left = file(p.app_logs.join("IDLE.log"), "old");
        let written = file(p.app_logs.join("BUSY.log"), "now");
        let lock = File::open(&busy).unwrap();
        lock.lock().unwrap();
        let out = run(&p, YES);
        assert!(runner.exists() && changed.exists() && busy.exists() && written.exists());
        assert!(!idle.exists() && !left.exists());
        for said in ["a flow is running on BUSY)", "killed run left DIRTY", "its app log is being written", "anytap runner stop"] {
            assert!(out.contains(said), "{out}");
        }
    }

    #[test]
    fn a_projects_runs_and_builds_go_and_nothing_else() {
        let (dir, p) = places();
        let project = dir.0.join("App");
        let gone = ["fast-ui/home/run/metrics.json", "fast-device/a/r/m", "fast-device-tests/x/a", "fast-ui-dd/Build/a"];
        let gone = gone.map(|f| file(project.join("build").join(f), "x"));
        let kept = file(project.join("build/Other/a"), "x");
        run(&p, Request { project: Some(&project), ..YES });
        assert!(gone.iter().all(|f| !f.exists()) && kept.exists());
    }

    #[test]
    fn a_scope_is_a_task_or_the_others() {
        let (dir, p) = places();
        let project = dir.0.join("App");
        let made = |task: &str, at: u64| {
            let folder = project.join("build").join(task).join("r1");
            file(folder.join("metrics.json"), "{}");
            aged(&folder, at);
            folder
        };
        let (home, dark) = (made("fast-ui/home", 10), made("fast-ui/home@dark", 20));
        let login = made("fast-device/login", 30);
        let build = file(project.join("build/fast-ui-dd/a"), "x");
        let of = |scope, task| Request { project: Some(&project), scope: Some(scope), task, ..YES };
        assert!(run(&p, Request { yes: false, ..of("current", Some("home")) }).contains("home@dark"));
        assert!(run(&p, of("others", None)).starts_with("TASK current=login\n"));
        assert!(!home.exists() && !dark.exists() && login.exists());
        run(&p, of("current", None));
        assert!(!login.exists() && build.exists());
        assert!(clean(&p, &of("current", None)).is_err() && clean(&p, &Request { project: None, ..of("current", None) }).is_err());
    }

    #[test]
    fn shared_builds_go_with_their_repo_or_above_a_cap() {
        let (dir, p) = places();
        let repo = dir.0.join("repo/.git");
        std::fs::create_dir_all(&repo).unwrap();
        let dd = |name: &str, common: &Path, at: u64| {
            let folder = p.derived_data.join(name);
            file(folder.join("payload"), &"x".repeat(800));
            aged(&file(folder.join(DD_METADATA), &json!({"common_dir": common}).to_string()), at);
            folder
        };
        let stale = dd("gone-1", &dir.0.join("gone/.git"), 5);
        let old = dd("repo-old", &repo, 10);
        let recent = dd("repo-recent", &repo, 20);
        let other = file(p.derived_data.join("other/x"), "x");
        let out = run(&p, Request::default());
        assert!(out.starts_with("DD-CACHE repos=4 ") && out.contains("has no repo metadata"), "{out}");
        assert!(stale.exists());
        run(&p, YES);
        assert!(!stale.exists() && old.exists());
        run(&p, Request { max_gb: Some(0.000001), ..YES });
        assert!(!old.exists() && recent.exists() && other.exists());
    }

    #[test]
    fn sizes_are_short() {
        let sizes = [0, 1023, 1024, 1536, 5 << 20, 3 << 30, 5000 << 30].map(human);
        assert_eq!(sizes, ["0B", "1023B", "1.0K", "1.5K", "5.0M", "3.0G", "5000.0G"]);
    }
}
