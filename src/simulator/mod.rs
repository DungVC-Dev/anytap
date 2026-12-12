//! `anytap simulator`: flows on the iOS Simulator and iPhone Duo, driven with the AXe program and `simctl`.

mod actions;
mod build;
mod device;
mod duo;
mod lease;
mod nodes;
mod preferences;
mod proc;
mod run;
mod session;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use serde_json::{Value, json};

use crate::phone::Result;
use crate::uimap::Trail;

// What CarPlay's flows need of the Simulator.
#[allow(unused_imports)]
pub(crate) use device::{baguette_executable, resolve_simulator};
#[allow(unused_imports)]
pub(crate) use duo::check_actions;
#[allow(unused_imports)]
pub(crate) use lease::{Lease, teardown};
#[allow(unused_imports)]
pub(crate) use session::{
    load as load_session, main as session_main, pointer as session_pointer, start as start_session,
};

/// A describe-ui call costs about a second: a tree younger than this, taken by the wait that just succeeded, is
/// still the screen the tap lands on.
pub(crate) const REUSE: f64 = 0.3;
const READ_ATTEMPTS: u32 = 3;
/// Dismissing a prompt is no progress toward the selector; a read can take 10 s under load.
const PROMPT_GRACE: f64 = 4.0;
/// Prompt taps one wait makes: a button that stays after its tap must not keep the wait alive.
const PROMPT_TAPS: u32 = 4;
const PROMPT_CLEAR: f64 = 8.0;
const AXE_XCODE: [&str; 4] = ["simulatorkit", "privateframeworks", "developer dir", "xcode-select"];
const AXE_XCODE_HINT: &str = "AXe could not load the simulator frameworks of the selected Xcode; Xcode 27 needs AXe 1.8.0 or newer \
(check `axe --version`), or rerun with DEVELOPER_DIR pointing at an Xcode 26 install";

pub(crate) type Nodes = Rc<Vec<Value>>;

/// One Simulator and what a run knows of it.
pub(crate) struct Sim {
    pub udid: String,
    read: Option<(Instant, Nodes)>,
    /// What was on screen when a wait gave up.
    missed: Nodes,
    /// The flow's way through the app, for the screen map.
    pub trail: Option<Trail>,
    /// The step under way.
    pub step: String,
    /// System alerts seen and not dismissed, with the first step that saw each.
    pub alerts: Vec<(String, String)>,
    /// Prompts tapped away by themselves.
    pub auto_tapped: Rc<RefCell<Vec<Value>>>,
    pub lease: Option<Lease>,
    /// The Simulator's settings before the run.
    pub previous_ui: Vec<(String, String)>,
    /// The app whose console is kept, and the file it goes to.
    app_log: Option<(String, PathBuf)>,
    duo_display: Option<String>,
    tap_settle: f64,
}

/// A read of a Simulator that is off will not boot it.
fn not_booted(error: &str) -> bool {
    error.contains("not booted") || error.contains("current state: Shutdown")
}

impl Sim {
    pub(crate) fn new(udid: &str) -> Self {
        Sim {
            udid: udid.into(),
            read: None,
            missed: Nodes::default(),
            trail: None,
            step: "prepare".into(),
            alerts: Vec::new(),
            auto_tapped: Rc::default(),
            lease: None,
            previous_ui: Vec::new(),
            app_log: None,
            duo_display: None,
            tap_settle: 0.0,
        }
    }

    pub(crate) fn journal(&mut self, key: &str, value: Value) {
        if let Some(lease) = &mut self.lease {
            lease.touch(key, value);
        }
    }

    /// The screen changes: the last read no longer shows it.
    pub(crate) fn invalidate(&mut self) {
        self.read = None;
    }

    /// [`Self::invalidate`] for a touch.
    fn touch(&mut self) {
        self.invalidate();
        if let Some(trail) = &mut self.trail {
            trail.touch();
        }
    }

    // MARK: - AXe

    fn axe_any(&self, args: &[&str]) -> Result<(Vec<String>, proc::Output)> {
        let mut words = vec![device::axe_executable()];
        words.extend(proc::words(args));
        words.extend(["--udid".into(), self.udid.clone()]);
        let mut output = proc::run_with(&words, proc::Options::default())?;
        // Right after a boot its automation session sometimes fails to come up once.
        if output.code != 0 && format!("{}\n{}", output.err, output.out).to_lowercase().contains("automation session") {
            proc::sleep(1.0)?;
            output = proc::run_with(&words, proc::Options::default())?;
        }
        Ok((words, output))
    }

    pub(crate) fn axe(&self, args: &[&str]) -> Result<proc::Output> {
        let (words, output) = self.axe_any(args)?;
        if output.code == 0 {
            return Ok(output);
        }
        let mut failure = output.failure(&words);
        let said = format!("{}\n{}", output.err, output.out).to_lowercase();
        if AXE_XCODE.iter().any(|m| said.contains(m)) {
            failure += &format!(" — {AXE_XCODE_HINT}");
        }
        Err(failure)
    }

    // MARK: - Reading

    /// What is on screen; a read at most `max_age` old will do.
    pub(crate) fn hierarchy(&mut self, max_age: f64) -> Result<Nodes> {
        if let Some((at, nodes)) = &self.read
            && max_age > 0.0
            && at.elapsed().as_secs_f64() <= max_age
        {
            return Ok(nodes.clone());
        }
        let mut last = String::new();
        // AXe fails now and then right after a launch, while the accessibility server comes up.
        for attempt in 1..=READ_ATTEMPTS {
            let tree = self
                .axe(&["describe-ui"])
                .and_then(|o| serde_json::from_str::<Value>(&o.out).map_err(|e| e.to_string()));
            match tree {
                Ok(tree) => {
                    let mut flat = Vec::new();
                    nodes::flatten(tree, &mut flat);
                    let flat = Rc::new(flat);
                    self.read = Some((Instant::now(), flat.clone()));
                    if let Some(trail) = &mut self.trail {
                        trail.read(&flat);
                    }
                    self.note_alert(&flat);
                    return Ok(flat);
                }
                Err(e) if not_booted(&e) => return Err(e),
                Err(e) => last = e,
            }
            proc::sleep(0.4 * f64::from(attempt))?;
        }
        Err(format!("describe-ui failed {READ_ATTEMPTS} times: {last}"))
    }

    fn note_alert(&mut self, nodes: &[Value]) {
        if let Some(sheet) = nodes::system_alert(nodes) {
            let title = nodes::alert_title(sheet);
            if !self.alerts.iter().any(|(t, _)| *t == title) {
                self.alerts.push((title, self.step.clone()));
            }
        }
    }

    fn forget_alert(&mut self, sheet: &Value) {
        let title = nodes::alert_title(sheet);
        self.alerts.retain(|(t, _)| *t != title);
    }

    // MARK: - Waiting

    /// Reads until `found`; declared prompts on the way are tapped away.
    fn wait_nodes(
        &mut self,
        found: &mut dyn FnMut(&[Value]) -> bool,
        timeout: f64,
        prompts: &[Value],
        mut max_age: f64,
    ) -> Result<Nodes> {
        self.missed = Nodes::default();
        let mut deadline = Instant::now() + proc::span(timeout);
        let mut seen = Nodes::default();
        let mut taps = 0;
        while Instant::now() < deadline {
            seen = self.hierarchy(max_age)?;
            max_age = 0.0;
            if taps < PROMPT_TAPS
                && let Some((button, sheet)) = nodes::prompt_target(&seen, prompts)
            {
                taps += 1;
                let (x, y) = nodes::center(button)?;
                self.tap_point(x, y, 0.08)?;
                let none = Value::Null;
                let sheet = sheet.unwrap_or(&none);
                self.forget_alert(sheet);
                let tapped = json!({"step": self.step, "alert": nodes::text(sheet, "AXLabel"), "button": nodes::text(button, "AXLabel")});
                self.auto_tapped.borrow_mut().push(tapped);
                self.invalidate();
                deadline = deadline.max(Instant::now() + proc::span(PROMPT_GRACE));
                continue;
            }
            if found(&seen) {
                return Ok(seen);
            }
            proc::sleep(0.12)?;
        }
        let labels = nodes::typed_labels(&seen, 25).join(", ");
        self.missed = seen;
        Err(format!("timed out waiting for UI selector; visible labels: [{labels}]"))
    }

    /// Any read, once declared prompts are gone.
    fn wait_any(&mut self, timeout: f64, prompts: &[Value], max_age: f64) -> Result<Nodes> {
        self.wait_nodes(&mut |_| true, timeout, prompts, max_age)
    }

    /// Waits for `found`, which is about `selector`: a miss is explained.
    fn wait_found(
        &mut self,
        selector: &Value,
        found: &mut dyn FnMut(&[Value]) -> bool,
        timeout: f64,
        prompts: &[Value],
        max_age: f64,
    ) -> Result<Nodes> {
        self.wait_nodes(found, timeout, prompts, max_age)
            .map_err(|e| format!("{e}{}", nodes::hints(selector, &self.missed)))
    }

    fn wait_selector(&mut self, selector: &Value, timeout: f64, prompts: &[Value], max_age: f64) -> Result<Nodes> {
        self.wait_found(selector, &mut |all| all.iter().any(|n| nodes::matches(n, selector)), timeout, prompts, max_age)
    }

    fn wait_absent(&mut self, selector: &Value, timeout: f64, prompts: &[Value]) -> Result<()> {
        let waited =
            self.wait_nodes(&mut |all| !all.iter().any(|n| nodes::matches(n, selector)), timeout, prompts, 0.0);
        let name = proc::plain(&selector["label"]);
        waited.map(|_| ()).map_err(|e| {
            format!("'{name}' is still on screen after {}s; visible labels: {}", proc::short(timeout), shown(&e))
        })
    }

    /// Fails the moment the selector shows.
    fn assert_absent(&mut self, selector: &Value, seconds: f64, prompts: &[Value]) -> Result<()> {
        let deadline = Instant::now() + proc::span(seconds);
        loop {
            let all = self.wait_any(seconds, prompts, 0.0)?;
            if all.iter().any(|n| nodes::matches(n, selector)) {
                let (name, labels) = (proc::plain(&selector["label"]), nodes::visible_labels(&all, 25).join(", "));
                return Err(format!("'{name}' appeared while asserting absence; visible labels: [{labels}]"));
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            proc::sleep(0.3)?;
        }
    }

    /// Waits until two reads in a row are the same; `false` when `timeout` ends first.
    fn wait_settled(&mut self, timeout: f64) -> bool {
        let deadline = Instant::now() + proc::span(timeout);
        let mut previous: Option<(String, Instant)> = None;
        loop {
            let Ok(all) = self.hierarchy(0.0) else { return false };
            let now = Instant::now();
            let signature = nodes::signature(&all);
            match &previous {
                Some((last, since)) if *last == signature => {
                    if now.duration_since(*since).as_secs_f64() >= 0.1 {
                        return true;
                    }
                }
                _ => previous = Some((signature, now)),
            }
            if now >= deadline || proc::sleep(0.1).is_err() {
                return false;
            }
        }
    }

    /// Taps away a declared prompt that came after the flow's last wait, before a step that reads nothing.
    fn clear_prompts(&mut self, prompts: &[Value]) -> Result<()> {
        if prompts.is_empty() {
            return Ok(());
        }
        let cleared = self.wait_any(PROMPT_CLEAR, prompts, REUSE);
        cleared.map(|_| ()).map_err(|e| {
            format!(
                "a declared prompt is still on screen after {}s; visible labels: {}",
                proc::short(PROMPT_CLEAR),
                shown(&e)
            )
        })
    }

    /// Reads until `complaint` has none; the last one becomes the failure.
    fn poll_until(
        &mut self,
        complaint: &mut dyn FnMut(&[Value]) -> Option<String>,
        timeout: f64,
        prompts: &[Value],
    ) -> Result<()> {
        let mut last = None;
        let waited = self.wait_nodes(
            &mut |all| {
                last = complaint(all);
                last.is_none()
            },
            timeout,
            prompts,
            0.0,
        );
        waited.map(|_| ()).map_err(|e| {
            let reason = last.unwrap_or_else(|| "a declared permission prompt kept covering the screen".into());
            format!("{reason} after {}s; visible labels: {}", proc::short(timeout), shown(&e))
        })
    }

    /// The top left node `selector` names that `accept` takes.
    fn resolve_node(
        &mut self,
        selector: &Value,
        timeout: f64,
        prompts: &[Value],
        accept: &dyn Fn(&Value) -> bool,
    ) -> Result<Value> {
        let found = |n: &Value| nodes::matches(n, selector) && nodes::tappable(n) && accept(n);
        let all = self.wait_found(selector, &mut |all| all.iter().any(found), timeout, prompts, REUSE)?;
        let hits = nodes::sorted(all.iter().filter(|n| found(n)), &["y", "x"]);
        nodes::on_screen_first(hits, &all).first().map(|n| (*n).clone()).ok_or("no node matched the selector".into())
    }
}

/// The labels a failed wait listed.
fn shown(error: &str) -> &str {
    error.rsplit("visible labels:").next().unwrap_or(error).trim()
}

pub fn main(args: &[String]) -> Result<i32> {
    match args.first().map(String::as_str) {
        Some("do") if !session::takes_do(&args[1..]) => run::run_do(&args[1..]),
        Some("shutdown") => run::shutdown(&args[1..]),
        Some("start" | "do" | "save" | "labels") => session::main(args),
        _ => run::flow(args),
    }
}

// MARK: - Arguments

/// A command's words and options. `Err` is the code to exit with: the usage was asked for, or is needed.
pub(crate) struct Parsed {
    pub words: Vec<String>,
    options: Vec<(String, String)>,
}

impl Parsed {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.options.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

/// `valued` options take a value, `flags` none; between `least` and `most` words are needed.
pub(crate) fn parse(
    args: &[String],
    usage: &str,
    valued: &[&str],
    flags: &[&str],
    words: [usize; 2],
) -> std::result::Result<Parsed, i32> {
    let refused = |why: String| {
        eprintln!("{}\nanytap simulator: error: {why}", usage.lines().next().unwrap_or_default());
        2
    };
    let mut parsed = Parsed { words: Vec::new(), options: Vec::new() };
    let mut args = args.iter();
    let mut rest = false;
    while let Some(a) = args.next() {
        if rest || !a.starts_with('-') || a == "-" {
            parsed.words.push(a.clone());
            continue;
        }
        let (name, inline) = a.split_once('=').map_or((a.as_str(), None), |(n, v)| (n, Some(v.to_owned())));
        if a == "--" {
            rest = true;
        } else if name == "--help" || name == "-h" {
            println!("{usage}");
            return Err(0);
        } else if flags.contains(&name) && inline.is_none() {
            parsed.options.push((name.into(), String::new()));
        } else if valued.contains(&name) {
            let next = || args.next().filter(|v| !v.starts_with("--")).cloned();
            match inline.or_else(next) {
                Some(value) => parsed.options.push((name.into(), value)),
                None => return Err(refused(format!("argument {name}: expected one argument"))),
            }
        } else {
            return Err(refused(format!("unrecognized arguments: {a}")));
        }
    }
    match parsed.words.len() {
        n if n < words[0] => Err(refused("the following arguments are required".into())),
        n if n > words[1] => Err(refused(format!("unrecognized arguments: {}", parsed.words[words[1]..].join(" ")))),
        _ => Ok(parsed),
    }
}

/// Refuses an option's value that is not one of `allowed`.
pub(crate) fn choice(
    parsed: &Parsed,
    usage: &str,
    name: &str,
    allowed: &[&str],
) -> std::result::Result<Option<String>, i32> {
    match parsed.get(name) {
        Some(v) if !allowed.contains(&v) => {
            let names: Vec<String> = allowed.iter().map(|a| format!("'{a}'")).collect();
            let usage = usage.lines().next().unwrap_or_default();
            eprintln!(
                "{usage}\nanytap simulator: error: argument {name}: invalid choice: '{v}' (choose from {})",
                names.join(", ")
            );
            Err(2)
        }
        v => Ok(v.map(str::to_owned)),
    }
}

/// An environment variable that says something.
pub(crate) fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        proc::words(list)
    }

    #[test]
    fn arguments_are_read() {
        let read = |list: &[&str]| parse(&args(list), "usage: x", &["--out"], &["--json"], [1, 1]);
        let a = read(&["f", "--out=o", "--json"]).ok().unwrap();
        assert_eq!(
            (a.words.as_slice(), a.get("--out"), a.has("--json"), a.has("--no")),
            (&["f".to_owned()][..], Some("o"), true, false)
        );
        for bad in [&["f", "--out"][..], &[], &["f", "g"], &["f", "--nope"]] {
            assert_eq!(read(bad).err(), Some(2));
        }
        assert_eq!(choice(&a, "usage: x", "--out", &["p"]).err(), Some(2));
    }

    #[test]
    fn a_read_is_retried_and_reused_until_a_touch() {
        let mut first = true;
        proc::tests::fake(move |_| {
            if std::mem::take(&mut first) {
                return Err("boom".into());
            }
            Ok(proc::Output { out: r#"[{"AXLabel": "A", "type": "Button"}]"#.into(), ..Default::default() })
        });
        let mut sim = Sim::new("SIM");
        assert_eq!(sim.hierarchy(0.0).unwrap()[0]["AXLabel"], "A");
        assert_eq!(proc::tests::calls().len(), 2);
        sim.hierarchy(REUSE).unwrap();
        assert_eq!(proc::tests::calls().len(), 2);
        sim.tap_point(1.0, 1.0, 0.0).unwrap();
        sim.hierarchy(REUSE).unwrap();
        assert_eq!(proc::tests::calls().len(), 4);
    }

    #[test]
    fn axe_s_failures_are_retried_and_explained() {
        let failing = |said: &'static str| {
            move |_: &[String]| Ok(proc::Output { code: 1, err: said.into(), ..Default::default() })
        };
        proc::tests::fake(failing("Error: automation session timed out"));
        assert!(Sim::new("SIM").axe(&["describe-ui"]).is_err());
        assert_eq!(proc::tests::calls().len(), 2);
        proc::tests::fake(failing("cannot load SimulatorKit"));
        assert!(Sim::new("SIM").axe(&["tap"]).unwrap_err().contains("AXe 1.8.0"));
        proc::tests::fake(failing("SIM is not booted"));
        assert!(Sim::new("SIM").hierarchy(0.0).unwrap_err().ends_with("SIM is not booted"));
        assert_eq!(proc::tests::calls().len(), 1);
    }
}
