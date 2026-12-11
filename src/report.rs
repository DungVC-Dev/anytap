//! A table of runs, a row per flow and a column per phone or Simulator. A variant (`flow@dark@xxl`) is a row of its own.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::options::{self, link, resolved};
use crate::phone::Result;

/// A value as Python printed it.
fn shown(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

fn first(run: &Value, keys: &[&str]) -> String {
    keys.iter().filter_map(|k| run[*k].as_str()).find(|s| !s.is_empty()).unwrap_or("?").to_owned()
}

/// The start of the id of the Simulator or iPhone a run was on.
fn target(run: &Value) -> String {
    first(run, &["simulator", "udid"]).chars().take(8).collect()
}

/// A CarPlay flow can have the id of its case, which stays when its name changes.
fn report_task(run: &Value) -> String {
    first(run, &["case", "task"])
}

fn load_runs(root: &Path, session: &str, since: &str) -> Vec<Value> {
    let mut runs = Vec::new();
    for path in options::metrics(root) {
        let Some(mut run) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).filter(Value::is_object) else {
            continue;
        };
        let folder = path.parent().unwrap_or(root);
        let name = folder.file_name().unwrap_or_default().to_string_lossy();
        let stamp = name.split('-').take(2).collect::<Vec<_>>().join("-");
        if (!session.is_empty() && run["session"] != session) || (!since.is_empty() && stamp.as_str() < since) {
            continue;
        }
        run["_stamp"] = json!(stamp);
        run["_dir"] = json!(folder);
        runs.push(run);
    }
    runs
}

struct Cell {
    task: String,
    target: String,
    run: Value,
    attempts: usize,
}

/// The latest run of each flow on each target.
fn cells(mut runs: Vec<Value>) -> Vec<Cell> {
    runs.sort_by_key(|r| r["_stamp"].as_str().unwrap_or_default().to_owned());
    let mut cells: Vec<Cell> = Vec::new();
    for run in runs {
        let (task, target) = (report_task(&run), target(&run));
        match cells.iter_mut().find(|c| c.task == task && c.target == target) {
            Some(c) => (c.run, c.attempts) = (run, c.attempts + 1),
            None => cells.push(Cell { task, target, run, attempts: 1 }),
        }
    }
    cells
}

fn passed(run: &Value) -> bool {
    run["status"] == "pass"
}

fn seconds(run: &Value) -> f64 {
    run["total_seconds"].as_f64().unwrap_or(0.0)
}

fn render(cells: &[Cell]) -> String {
    let mut targets: Vec<&str> = cells.iter().map(|c| c.target.as_str()).collect();
    targets.sort_unstable();
    targets.dedup();
    // A variant goes under its flow.
    let mut tasks: Vec<&str> = cells.iter().map(|c| c.task.as_str()).collect();
    tasks.sort_by_key(|t| (t.split('@').next(), *t));
    tasks.dedup();
    let mut lines = vec![format!("| flow | {} |", targets.join(" | ")), format!("|---|{}", "---|".repeat(targets.len()))];
    for task in tasks {
        let mut row = vec![task.to_owned()];
        for target in &targets {
            let Some(c) = cells.iter().find(|c| c.task == task && c.target == *target) else {
                row.push("—".into());
                continue;
            };
            let mut label = format!("{} {:.0}s", shown(&c.run["status"]).to_uppercase(), seconds(&c.run));
            if c.attempts > 1 {
                label.push_str(&format!(" ×{}", c.attempts));
            }
            if !passed(&c.run) {
                label.push_str(&format!(" @{}", c.run.get("step").map_or("?".into(), shown)));
            }
            row.push(label);
        }
        lines.push(format!("| {} |", row.join(" | ")));
    }
    let failures: Vec<&Cell> = cells.iter().filter(|c| !passed(&c.run)).collect();
    if !failures.is_empty() {
        lines.extend([String::new(), "Failures:".into()]);
    }
    for Cell { run, target, .. } in failures {
        lines.push(format!("- {} [{target}] step={}: {}", shown(&run["task"]), shown(&run["step"]), shown(&run["error"])));
        lines.push(format!("  artifacts: {}", link(Path::new(run["_dir"].as_str().unwrap_or_default()))));
    }
    let videos: Vec<&str> = cells.iter().filter_map(|c| c.run["video"].as_str()).filter(|v| !v.is_empty()).collect();
    if !videos.is_empty() {
        lines.extend([String::new(), "Videos:".into()]);
    }
    lines.extend(videos.iter().map(|v| format!("- {}", link(Path::new(v)))));
    let total: f64 = cells.iter().map(|c| seconds(&c.run)).sum();
    let good = cells.iter().filter(|c| passed(&c.run)).count();
    lines.extend([String::new(), format!("{good}/{} PASS, device-seconds={total:.0}", cells.len())]);
    lines.join("\n")
}

/// JSON two spaces deep, in ASCII.
pub fn ascii_json(value: &Value) -> String {
    let text = format!("{value:#}");
    let mut out = String::new();
    for c in text.chars() {
        match c.is_ascii() {
            true => out.push(c),
            false => c.encode_utf16(&mut [0; 2]).iter().for_each(|u| out.push_str(&format!("\\u{u:04x}"))),
        }
    }
    out
}

const HELP: &str = "usage: anytap report [-h] --root ROOT [--session SESSION] [--since SINCE] [--json]

Collate anytap simulator runs into one flow × simulator table (appearance / Dynamic Type variants
run with --appearance / --content-size appear as their own `flow@dark@xxl` rows).

    anytap report --root <project>/build/fast-ui --session <name>
    anytap report --root <project>/build/fast-ui --since 20260908-140000

options:
  -h, --help         show this help message and exit
  --root ROOT        <project>/build/fast-ui
  --session SESSION  Only runs tagged with this --session
  --since SINCE      Only runs at/after YYYYmmdd-HHMMSS
  --json";

pub fn main(args: &[String]) -> Result<i32> {
    let o = match options::parse(HELP, args, &["--root", "--session", "--since"], &["--json"], 0) {
        Ok(o) => o,
        Err(code) => return Ok(code),
    };
    let Some(root) = o.get("--root") else { return Ok(o.wrong("the following arguments are required: --root")) };
    let (session, since) = (o.get("--session").unwrap_or(""), o.get("--since").unwrap_or(""));
    if session.is_empty() && since.is_empty() {
        return Ok(o.wrong("pass --session or --since"));
    }
    let cells = cells(load_runs(&resolved(Path::new(root)), session, since));
    if cells.is_empty() {
        eprintln!("no runs matched");
        return Ok(1);
    }
    if o.has("--json") {
        let runs: Map<String, Value> = cells.into_iter().map(|c| (format!("{}@{}", c.task, c.target), c.run)).collect();
        println!("{}", ascii_json(&Value::Object(runs)));
    } else {
        println!("{}", render(&cells));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Scratch;

    #[test]
    fn a_run_is_named_by_its_target_and_case() {
        assert_eq!(target(&json!({"udid": "00000000-00000001"})), "00000000");
        assert_eq!(target(&json!({"simulator": "ABCDEF12-3456"})), "ABCDEF12");
        assert_eq!(target(&json!({})), "?");
        assert_eq!(report_task(&json!({"task": "route-loss", "case": "CPR-01"})), "CPR-01");
        assert_eq!(ascii_json(&json!("é🚗")), r#""\u00e9\ud83d\ude97""#);
    }

    #[test]
    fn the_latest_attempt_counts() {
        let dir = Scratch::new(&std::env::temp_dir(), "anytap-report").unwrap();
        let run = |task: &str, stamp: &str, sim: &str, status: &str, extra: Value| {
            let dir = dir.0.join(task).join(format!("{stamp}-{sim}-1"));
            std::fs::create_dir_all(&dir).unwrap();
            let mut m = json!({"task": task, "simulator": sim, "session": "s1", "status": status, "total_seconds": 10.0, "step": "02_wait"});
            m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            std::fs::write(dir.join("metrics.json"), m.to_string()).unwrap();
        };
        run("a", "20260101-000001", "SIM1XXXX", "fail", json!({}));
        run("a", "20260101-000002", "SIM1XXXX", "pass", json!({"video": "/v/final.mp4"}));
        run("a", "20260101-000001", "SIM2XXXX", "fail", json!({"error": "boom"}));
        run("a@dark", "20260101-000001", "SIM2XXXX", "pass", json!({}));
        run("a-b", "20260101-000001", "SIM2XXXX", "pass", json!({"session": "s2"}));
        let text = render(&cells(load_runs(&dir.0, "s1", "")));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "| flow | SIM1XXXX | SIM2XXXX |");
        assert_eq!(lines[2], "| a | PASS 10s ×2 | FAIL 10s @02_wait |");
        assert_eq!(lines[3], "| a@dark | — | PASS 10s |");
        assert!(text.contains("- a [SIM2XXXX] step=02_wait: boom\n  artifacts: file:///") && text.contains("- file:///v/final.mp4\n"));
        assert!(text.ends_with("\n\n2/3 PASS, device-seconds=30"));
        assert_eq!(load_runs(&dir.0, "", "20260101-000002").len(), 1);
    }
}
