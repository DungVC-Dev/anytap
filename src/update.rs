//! Updates from npm. A copy installed with `npm install -g` looks for a newer one once a day, after a command, and
//! installs it when nothing of anytap runs. A new major version waits for `anytap update`.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::cli::home;
use crate::phone::Result;

const DAY: Duration = Duration::from_secs(24 * 3600);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

fn state(name: &str) -> PathBuf {
    home().join(".local/share/anytap").join(name)
}

/// The npm prefix this program was installed under: `<prefix>/lib/node_modules/anytap/bin/anytap`.
fn prefix(program: &Path) -> Option<PathBuf> {
    let package = program.parent()?.parent()?;
    let prefix = package.parent()?.parent()?.parent()?;
    package.ends_with("lib/node_modules/anytap").then(|| prefix.to_owned())
}

fn installed() -> Option<PathBuf> {
    prefix(&std::env::current_exe().and_then(std::fs::canonicalize).ok()?)
}

fn enabled() -> bool {
    std::env::var_os("ANYTAP_NO_UPDATE").is_none() && !state("update-off").exists()
}

fn numbers(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = version.split('.').map(str::parse).collect::<std::result::Result<_, _>>().ok()?;
    parts.try_into().ok()
}

/// Whether `latest` is newer; by itself only within what is not a breaking change (0.1 to 0.2 is one).
fn wanted(current: &str, latest: &str, by_itself: bool) -> bool {
    let (Some(old), Some(new)) = (numbers(current), numbers(latest)) else { return false };
    let breaking = old[0] != new[0] || (old[0] == 0 && old[1] != new[1]);
    new > old && !(by_itself && breaking)
}

fn latest() -> Result<String> {
    let out = Command::new("curl")
        .args(["-fsS", "--max-time", "15", "https://registry.npmjs.org/anytap/latest"])
        .output()
        .map_err(|e| e.to_string())?;
    let answer: Option<Value> = serde_json::from_slice(&out.stdout).ok();
    answer.and_then(|a| a["version"].as_str().map(str::to_owned)).ok_or("npm did not say what the latest version is".into())
}

/// Other commands, helpers or engines of anytap.
fn busy() -> bool {
    let me = std::process::id().to_string();
    let found = Command::new("pgrep").args(["-f", r"^[^ ]*anytap( |$)|/anytap/engines/scripts/"]).output();
    found.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|p| p != me))
}

fn install(prefix: &Path, version: &str) -> Result<()> {
    let own = prefix.join("bin/npm");
    let npm = if own.is_file() { own } else { "npm".into() };
    // npm is a script of the node beside it.
    let path = std::env::var("PATH").unwrap_or_default();
    let out = Command::new(npm)
        .env("PATH", format!("{}:{path}", prefix.join("bin").display()))
        .args(["install", "--global", "--ignore-scripts", "--no-fund", "--no-audit", "--prefix"])
        .arg(prefix)
        .arg(format!("anytap@{version}"))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("npm: {e}"))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(format!("npm could not install anytap {version}: {}", said.lines().find(|l| !l.trim().is_empty()).unwrap_or("?")));
    }
    // The skills an agent already has change with it.
    let _ = Command::new(prefix.join("bin/anytap")).args(["setup", "--refresh"]).stdout(Stdio::null()).status();
    Ok(())
}

/// After a command: once a day, looks for an update in the background.
pub fn look() {
    if !enabled() || installed().is_none() {
        return;
    }
    let checked = state("update-checked");
    let last = std::fs::metadata(&checked).and_then(|m| m.modified()).ok();
    if last.is_some_and(|t| SystemTime::now().duration_since(t).is_ok_and(|age| age < DAY)) {
        return;
    }
    let _ = std::fs::create_dir_all(state(""));
    if std::fs::write(&checked, "").is_err() {
        return;
    }
    if let Ok(me) = std::env::current_exe() {
        let quiet = || Stdio::null();
        let _ = Command::new(me).args(["update", "--auto"]).stdin(quiet()).stdout(quiet()).stderr(quiet()).process_group(0).spawn();
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let word = args.first().map(String::as_str);
    match word {
        Some("off") => {
            std::fs::create_dir_all(state("")).and_then(|()| std::fs::write(state("update-off"), "")).map_err(|e| e.to_string())?;
            println!("AUTO-UPDATE off");
        }
        Some("on") => {
            let _ = std::fs::remove_file(state("update-off"));
            println!("AUTO-UPDATE on");
        }
        Some("status") => {
            let by_npm = if installed().is_some() { "" } else { " (this copy was not installed with npm install -g: it does not update)" };
            println!("AUTO-UPDATE {}{by_npm} version={CURRENT} latest={}", if enabled() { "on" } else { "off" }, latest()?);
        }
        Some("--auto") => {
            let version = latest()?;
            let Some(prefix) = installed().filter(|_| wanted(CURRENT, &version, true)) else { return Ok(0) };
            // A run is never changed under its feet.
            for _ in 0..40 {
                if !busy() {
                    return install(&prefix, &version).map(|()| 0);
                }
                std::thread::sleep(Duration::from_secs(15));
            }
        }
        None => {
            let version = latest()?;
            if !wanted(CURRENT, &version, false) {
                println!("UP TO DATE version={CURRENT}");
                return Ok(0);
            }
            let prefix = installed().ok_or(format!("anytap {version} is out; get it with: npm install -g anytap"))?;
            if busy() {
                return Err("anytap is running: finish that first (`anytap stop`)".into());
            }
            install(&prefix, &version)?;
            println!("UPDATED {CURRENT} → {version}");
        }
        _ => return Err("usage: anytap update [on|off|status]".into()),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_updates_itself_only_to_what_breaks_nothing() {
        assert!(wanted("0.1.0", "0.1.1", true) && wanted("1.2.3", "1.10.0", true));
        assert!(!wanted("0.1.0", "0.2.0", true) && wanted("0.1.0", "0.2.0", false));
        assert!(!wanted("1.9.0", "2.0.0", true) && wanted("1.9.0", "2.0.0", false));
        assert!(!wanted("1.0.0", "1.0.0", false) && !wanted("1.0.1", "1.0.0", false) && !wanted("1.0.0", "1.1.0-beta", false));
    }

    #[test]
    fn only_a_global_npm_install_is_updated() {
        assert_eq!(prefix(Path::new("/opt/homebrew/lib/node_modules/anytap/bin/anytap")), Some("/opt/homebrew".into()));
        assert_eq!(prefix(Path::new("/x/project/node_modules/anytap/bin/anytap")), None);
        assert_eq!(prefix(Path::new("/x/anytap/bin/anytap")), None);
    }
}
