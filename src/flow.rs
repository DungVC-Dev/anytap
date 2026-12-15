//! Flows and `do` actions: what each step does on the phone.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use base64::Engine;
use ictl_device::Button;
use ictl_device::hid::ascii_to_usage;
use serde_json::{Map, Value, json};
use tokio::time::sleep;

use crate::phone::{Phone, Result, take_failure};
use crate::screen::{Frame, Screen, has_selector, plain, prompt_choice, type_matches, without_type};

type Action = Map<String, Value>;

/// What [`Runner::perform`] answers.
pub const ACTIONS: [&str; 43] = [
    "activate", "assert_absent", "assert_clipboard", "assert_count", "assert_value", "back", "clear_text",
    "dismiss_keyboard", "double_tap", "drag", "dump", "edge_swipe", "key_combo", "launch", "long_press", "open_url",
    "orientation", "pause", "pinch", "press_button", "press_key", "pull_to_refresh", "screenshot", "scroll_to",
    "set_appearance", "set_clipboard", "set_location", "set_picker", "set_slider", "set_switch", "swipe", "tap_alert",
    "tap_first", "tap_label", "tap_nearest", "tap_point", "terminate", "two_finger_drag", "two_finger_tap", "type_text",
    "wait", "wait_absent", "wait_change",
];
/// The steps only an iPhone over USB takes (Device Hub's controls, several fingers, a slider's or wheel's step).
pub const IPHONE_ONLY: [&str; 10] = [
    "assert_clipboard", "orientation", "pinch", "set_appearance", "set_clipboard", "set_location", "set_picker",
    "set_slider", "two_finger_drag", "two_finger_tap",
];
pub const ANDROID_BUTTONS: [&str; 5] = ["back", "home", "recents", "volume_down", "volume_up"];
const ANDROID_BACK: u64 = 4;
const ANDROID_RECENTS: u64 = 187;

pub struct Runner {
    pub phone: Phone,
    current: String,
    /// The app last brought to the front, and its process.
    front: Option<(String, u64)>,
    /// What each app was last launched with: a relaunch keeps it.
    arguments: HashMap<String, Vec<String>>,
    prompts: Vec<Value>,
    dismissed: Vec<Value>,
    screenshots: Vec<Value>,
    labels: Vec<String>,
    /// The last read, until something touches the screen.
    last: Option<Screen>,
}

fn number(a: &Action, key: &str) -> Option<f64> {
    a.get(key).and_then(Value::as_f64)
}

fn text<'a>(a: &'a Action, key: &str) -> Option<&'a str> {
    a.get(key).and_then(Value::as_str)
}

fn flag(a: &Action, key: &str) -> bool {
    a.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn point(v: Option<&Value>) -> Option<(f64, f64)> {
    match v?.as_array()?.as_slice() {
        [x, y] => Some((x.as_f64()?, y.as_f64()?)),
        _ => None,
    }
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|l| l.iter().map(plain).collect()).unwrap_or_default()
}

/// Seconds out of a flow: never negative, never absurd.
fn span(seconds: f64) -> Duration {
    Duration::from_secs_f64(if seconds.is_finite() { seconds.clamp(0.0, 3600.0) } else { 0.0 })
}

async fn pause(seconds: f64) {
    let end = Instant::now() + span(seconds);
    while !crate::stopping() && Instant::now() < end {
        sleep(Duration::from_millis(200).min(end - Instant::now())).await;
    }
}

/// A last step that read the screen already: the closing read would add nothing.
fn ends_with_read(a: &Action) -> bool {
    a.contains_key("expect")
        || match text(a, "type") {
            Some("wait" | "wait_change" | "wait_absent" | "assert_absent" | "dump" | "scroll_to") => true,
            Some("tap_nearest") => a.contains_key("success"),
            _ => false,
        }
}

/// The keyboard usage of a `press_key` name: what a hardware keyboard has besides its characters.
fn named_key(name: &str) -> Option<u64> {
    Some(match name {
        "return" | "enter" => 0x28,
        "escape" => 0x29,
        "delete" | "backspace" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "home" => 0x4A,
        "page_up" => 0x4B,
        "forward_delete" => 0x4C,
        "end" => 0x4D,
        "page_down" => 0x4E,
        f if f.len() <= 3 && f.starts_with('f') => match f[1..].parse::<u64>() {
            Ok(n @ 1..=12) => 0x39 + n,
            _ => return None,
        },
        _ => return None,
    })
}

/// A `press_key` key: a named one, or one character a US keyboard has (Shift held for a capital or a symbol).
fn pressed_key(name: &str) -> Option<(u64, Vec<u64>)> {
    if let Some(k) = named_key(name) {
        return Some((k, Vec::new()));
    }
    let mut chars = name.chars();
    let (usage, shift) = chars.next().filter(|_| chars.next().is_none()).and_then(ascii_to_usage)?;
    Some((usage, if shift { vec![0xE1] } else { Vec::new() }))
}

fn edge_points(edge: &str, at: f64, distance: f64, s: &Frame) -> Option<((f64, f64), (f64, f64))> {
    let (x, y) = (s.x + s.w * at, s.y + s.h * at);
    Some(match edge {
        "left" => ((s.x + 1.0, y), (s.x + s.w * distance, y)),
        "right" => ((s.x + s.w - 1.0, y), (s.x + s.w * (1.0 - distance), y)),
        "top" => ((x, s.y + 1.0), (x, s.y + s.h * distance)),
        "bottom" => ((x, s.y + s.h - 1.0), (x, s.y + s.h * (1.0 - distance))),
        _ => return None,
    })
}

/// The finger's way for a swipe `direction` across `area`.
fn swipe_points(direction: &str, f: &Frame) -> Option<((f64, f64), (f64, f64))> {
    let (x, y) = f.mid();
    let (top, bottom) = (f.y + f.h * 0.3, f.y + f.h * 0.7);
    let (left, right) = (f.x + f.w * 0.2, f.x + f.w * 0.8);
    Some(match direction {
        "up" => ((x, bottom), (x, top)),
        "down" => ((x, top), (x, bottom)),
        "left" => ((right, y), (left, y)),
        "right" => ((left, y), (right, y)),
        _ => return None,
    })
}

/// Two fingers on a line through the middle of `f`, apart by a fifth of its smaller side times `scale` at the end
/// (a pinch out for a scale above 1), or from six tenths of it down to that times `scale` (a pinch in).
fn pinch_paths(f: &Frame, scale: f64) -> [((f64, f64), (f64, f64)); 2] {
    let (x, y) = f.mid();
    let side = f.w.min(f.h);
    let (from, to) = if scale >= 1.0 {
        let from = side * 0.2;
        (from, (from * scale).min(side * 0.9))
    } else {
        let from = side * 0.6;
        (from, (from * scale).max(20.0))
    };
    let at = |gap: f64, sign: f64| (x + sign * gap / 2.0, y);
    [(at(from, -1.0), at(to, -1.0)), (at(from, 1.0), at(to, 1.0))]
}

/// Two fingers side by side, `spread` points apart, moving `dy` of `f`'s height (negative is up), centred `at` (0-1)
/// down it: the runner's two_finger_drag.
fn two_finger_paths(f: &Frame, dy: f64, spread: f64, at: f64) -> [((f64, f64), (f64, f64)); 2] {
    let (x, _) = f.mid();
    let y = f.y + f.h * at;
    let travel = f.h * dy;
    let finger = |dx: f64| ((x + dx, y - travel / 2.0), (x + dx, y + travel / 2.0));
    [finger(-spread / 2.0), finger(spread / 2.0)]
}

/// A slider's value as a percent: UIKit says "50%", SwiftUI the fraction "0.5".
fn slider_percent(value: &str) -> Option<f64> {
    let v = value.trim();
    match v.strip_suffix('%') {
        Some(p) => p.trim().parse().ok(),
        None => v.parse::<f64>().ok().filter(|f| (0.0..=1.0).contains(f)).map(|f| f * 100.0),
    }
}

/// Whether a wheel showing `shown` is at the row `option` (a row can say more: "June 2026").
fn picker_shows(shown: &str, option: &str) -> bool {
    shown == option || shown.starts_with(&format!("{option} ")) || shown.starts_with(&format!("{option},"))
}

/// Why `actual` fails equals / not_equals / contains / matches; `None` when it passes.
fn check_text(actual: &str, a: &Action) -> Result<Option<String>> {
    let mut checked = false;
    for key in ["equals", "not_equals", "contains", "matches"] {
        let Some(expected) = a.get(key).map(plain) else { continue };
        checked = true;
        let failure = match key {
            "equals" if actual != expected => Some(format!("is '{actual}', expected '{expected}'")),
            "not_equals" if actual == expected => Some(format!("is still '{actual}'")),
            "contains" if !actual.contains(&expected) => {
                Some(format!("is '{actual}', expected it to contain '{expected}'"))
            }
            "matches" => {
                let re = regex::Regex::new(&expected).map_err(|e| format!("bad regex /{expected}/: {e}"))?;
                (!re.is_match(actual)).then(|| format!("is '{actual}', expected it to match /{expected}/"))
            }
            _ => None,
        };
        if failure.is_some() {
            return Ok(failure);
        }
    }
    if checked { Ok(None) } else { Err("needs equals, not_equals, contains or matches".into()) }
}

fn count_failure(count: usize, a: &Action) -> Option<String> {
    let count = count as f64;
    if let Some(n) = number(a, "count").filter(|n| count != n.trunc()) {
        return Some(format!("expected {}", n.trunc()));
    }
    if let Some(n) = number(a, "min").filter(|n| count < n.trunc()) {
        return Some(format!("expected at least {}", n.trunc()));
    }
    number(a, "max").filter(|n| count > n.trunc()).map(|n| format!("expected at most {}", n.trunc()))
}

/// The share of the screen below the status bar that differs between two screenshots.
fn changed_ratio(a: &[u8], b: &[u8]) -> Option<f64> {
    if a == b {
        return Some(0.0);
    }
    let decode = |png: &[u8]| -> Option<(Vec<u8>, usize, usize)> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().ok()?;
        let mut pixels = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut pixels).ok()?;
        Some((pixels, info.line_size, info.color_type.samples()))
    };
    let ((a, line, samples), (b, line_b, _)) = (decode(a)?, decode(b)?);
    if a.len() != b.len() || line != line_b {
        return None;
    }
    let (mut total, mut changed) = (0usize, 0usize);
    let rows = a.len() / line;
    for row in (rows * 7 / 100..rows).step_by(4) {
        for x in (0..line - samples).step_by(samples * 4) {
            let at = row * line + x;
            total += 1;
            changed += usize::from((0..samples.min(3)).any(|c| a[at + c].abs_diff(b[at + c]) >= 12));
        }
    }
    Some(changed as f64 / total.max(1) as f64)
}

impl Runner {
    pub fn new(phone: Phone) -> Self {
        Runner {
            phone,
            current: String::new(),
            front: None,
            arguments: HashMap::new(),
            prompts: Vec::new(),
            dismissed: Vec::new(),
            screenshots: Vec::new(),
            labels: Vec::new(),
            last: None,
        }
    }

    /// Answers one request; the second value says the server is to end.
    pub async fn handle(&mut self, request: &Value) -> (Value, bool) {
        let op = request.get("op").and_then(Value::as_str).unwrap_or_default();
        if op == "ping" {
            return (json!({"status": "pass", "pong": true, "platform": self.phone.platform(), "simulator": self.phone.simulator(), "version": env!("CARGO_PKG_VERSION")}), false);
        }
        if op == "stop" {
            return (json!({"status": "pass"}), true);
        }
        // A request answers only the prompts it declares itself.
        self.prompts = request.get("optional_permission_labels").and_then(Value::as_array).cloned().unwrap_or_default();
        self.dismissed.clear();
        self.screenshots.clear();
        self.last = None;
        self.phone.refresh().await;
        self.phone.keep_awake().await;
        let log = request.get("log").and_then(Value::as_str).map(std::path::PathBuf::from);
        let logged = log.is_some();
        if let Err(e) = self.phone.start_log(log).await {
            return (json!({"status": "fail", "error": format!("the app's log cannot be read: {e}")}), false);
        }
        let apps = [&request["flow"]["app"]["bundle_id"], &request["action"]["app"]].into_iter();
        let apps = apps.chain(request["actions"].as_array().into_iter().flatten().map(|a| &a["app"]));
        let tested = { apps }.find_map(Value::as_str).unwrap_or(&self.current).to_owned();
        let mut stop = false;
        let empty = Action::new();
        let mut response = match op {
            "lock" => match self.phone.press(Button::Lock).await {
                Ok(()) => {
                    stop = true;
                    json!({"status": "pass"})
                }
                Err(e) => json!({"status": "fail", "error": e}),
            },
            "flow" => self.run_flow(request.get("flow").and_then(Value::as_object).unwrap_or(&empty)).await,
            "action" => {
                let action = request.get("action").and_then(Value::as_object).unwrap_or(&empty);
                let mut r = self.run_actions(&[Value::Object(action.clone())]).await;
                let result = r["results"].get(0).cloned().unwrap_or(json!({}));
                let r = r.as_object_mut().expect("an object");
                r.remove("results");
                r.remove("step");
                if r["status"] == "pass" {
                    r.insert("result".into(), result);
                }
                Value::Object(r.clone())
            }
            "actions" => {
                let none = Vec::new();
                self.run_actions(request.get("actions").and_then(Value::as_array).unwrap_or(&none)).await
            }
            op => json!({"status": "fail", "error": format!("unknown op '{op}'")}),
        };
        if logged && let Err(e) = self.phone.end_log(&tested).await {
            response["log_error"] = json!(e);
        }
        response["screenshots"] = json!(self.screenshots);
        if !self.dismissed.is_empty() {
            response["dismissed"] = json!(self.dismissed);
        }
        (response, stop)
    }

    async fn run_actions(&mut self, actions: &[Value]) -> Value {
        let empty = Action::new();
        let mut results = Vec::new();
        for (i, action) in actions.iter().enumerate() {
            let action = action.as_object().unwrap_or(&empty);
            match self.execute(action, i + 1).await {
                Ok(Some(mut r)) => {
                    r["step"] = json!(i + 1);
                    results.push(r);
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = self.read().await;
                    return json!({"status": "fail", "step": i + 1, "error": e, "results": results, "labels": self.labels});
                }
            }
        }
        if !actions.last().and_then(Value::as_object).is_some_and(ends_with_read) {
            let _ = self.stable_read(1.5).await;
        }
        json!({"status": "pass", "results": results, "labels": self.labels})
    }

    async fn run_flow(&mut self, flow: &Action) -> Value {
        let empty = Action::new();
        let setup = flow.get("setup").and_then(Value::as_object).unwrap_or(&empty);
        let mut results: Vec<Value> = Vec::new();
        let mut step = "launch".to_owned();
        let mut failure = None;
        self.prompts =
            setup.get("optional_permission_labels").and_then(Value::as_array).cloned().unwrap_or_default();
        match flow.get("app").and_then(|a| a.get("bundle_id")).and_then(Value::as_str) {
            None => failure = Some("missing app.bundle_id".to_owned()),
            Some(bundle) => {
                self.current = bundle.to_owned();
                let launches = setup.get("launch").and_then(Value::as_bool).unwrap_or(true);
                let arguments = strings(setup.get("launch_arguments"));
                if let Err(e) = self.bring_up(bundle, launches.then_some(arguments), None).await {
                    failure = Some(e);
                }
            }
        }
        if failure.is_none() {
            for (i, action) in flow.get("actions").and_then(Value::as_array).into_iter().flatten().enumerate() {
                let action = action.as_object().unwrap_or(&empty);
                step = format!("{:02}_{}", i + 1, text(action, "type").unwrap_or("unknown"));
                match self.execute(action, i + 1).await {
                    Ok(Some(mut r)) => {
                        r["step"] = json!(i + 1);
                        results.push(r);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
            }
        }
        // The runner's flows end upright too.
        if let Ok(p) = self.phone.iphone("orientation")
            && p.turned
            && let Err(e) = p.orient("portrait").await
        {
            failure = failure.or(Some(format!("the phone could not be turned back upright: {e}")));
        }
        match failure {
            None => json!({"status": "pass", "results": results, "labels": self.labels}),
            Some(e) => {
                let _ = self.capture("failure").await;
                json!({"status": "fail", "step": step, "error": e, "results": results, "labels": self.labels})
            }
        }
    }

    // MARK: - Reading

    async fn read(&mut self) -> Result<Screen> {
        let s = self.phone.read().await?;
        self.labels = s.labels();
        self.last = Some(s.clone());
        Ok(s)
    }

    /// Reads until two reads agree on the layout, or `seconds` pass.
    async fn stable_read(&mut self, seconds: f64) -> Result<Screen> {
        let deadline = Instant::now() + span(seconds);
        let mut previous = self.read().await?;
        loop {
            sleep(Duration::from_millis(50)).await;
            let now = self.read().await?;
            if (!now.nodes.is_empty() && now.layout() == previous.layout()) || Instant::now() >= deadline {
                return Ok(now);
            }
            previous = now;
        }
    }

    /// Reads until `found` answers.
    async fn until<T>(&mut self, seconds: f64, mut found: impl FnMut(&Screen) -> Option<T>) -> Result<(Screen, T)> {
        let deadline = Instant::now() + span(seconds);
        loop {
            if crate::stopping() {
                return Err("stopped".into());
            }
            let s = self.read().await?;
            if !self.answer_prompt(&s).await? && let Some(t) = found(&s) {
                return Ok((s, t));
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for UI selector; visible labels: {:?}", self.labels));
            }
            sleep(Duration::from_millis(40)).await;
        }
    }

    /// Where to touch what `find` finds, once it stopped moving: two reads in a row have it at one place.
    async fn target(&mut self, seconds: f64, find: impl Fn(&Screen) -> Option<usize>) -> Result<(Screen, usize)> {
        let deadline = Instant::now() + span(seconds);
        let before = self.last.clone().and_then(|s| find(&s).map(|i| s.nodes[i].frame.key()));
        let (mut s, mut i) = self.until(seconds, &find).await?;
        let mut last = before;
        let settled = Instant::now() + Duration::from_millis(1500);
        while last != Some(s.nodes[i].frame.key()) && Instant::now() < settled {
            last = Some(s.nodes[i].frame.key());
            sleep(Duration::from_millis(50)).await;
            s = self.read().await?;
            i = match find(&s) {
                Some(i) => i,
                None => {
                    let left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
                    let (screen, found) = self.until(left, &find).await?;
                    s = screen;
                    found
                }
            };
        }
        Ok((s, i))
    }

    /// [`Self::target`]'s touch point; a target a floating bar covers is scrolled clear of it first.
    async fn touch_target(&mut self, seconds: f64, find: impl Fn(&Screen) -> Option<usize>) -> Result<((f64, f64), &'static str)> {
        for _ in 0..3 {
            let (s, i) = self.target(seconds, &find).await?;
            if let Some(p) = s.touch_point(i) {
                return Ok((p, s.nodes[i].kind));
            }
            let (x, y) = s.bounds.mid();
            let way = if s.nodes[i].frame.mid().1 > y { -120.0 } else { 120.0 };
            self.drag((x, y), (x, y + way), 0.0, 0.4).await?;
            pause(0.4).await;
        }
        Err(format!("the target is covered by a bar; visible labels: {:?}", self.labels))
    }

    /// Taps away a prompt the request declared; whether it did.
    async fn answer_prompt(&mut self, s: &Screen) -> Result<bool> {
        if self.prompts.is_empty() {
            return Ok(false);
        }
        let Some((title, buttons)) = s.alert() else { return Ok(false) };
        let names: Vec<&str> = buttons.iter().map(|i| s.nodes[*i].label.as_str()).collect();
        let Some(choice) = prompt_choice(&title, &names, &self.prompts) else { return Ok(false) };
        let i = buttons[names.iter().position(|n| *n == choice).expect("one of them")];
        self.last = None;
        self.phone.tap(s.nodes[i].frame.mid()).await?;
        let entry = json!({"title": title, "tapped": choice});
        if self.dismissed.last() != Some(&entry) {
            self.dismissed.push(entry);
        }
        sleep(Duration::from_millis(300)).await;
        Ok(true)
    }

    // MARK: - Touching

    fn touching(&mut self) {
        self.last = None;
    }

    async fn tap(&mut self, p: (f64, f64)) -> Result<()> {
        self.touching();
        self.phone.tap(p).await
    }

    async fn drag(&mut self, from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()> {
        self.touching();
        self.phone.drag(from, to, hold, seconds).await
    }

    async fn swipe(&mut self, a: &Action, area: Option<Frame>) -> Result<()> {
        let (from, to) = match (point(a.get("from")), point(a.get("to"))) {
            (Some(f), Some(t)) => (f, t),
            _ => {
                let area = match area {
                    Some(a) => a,
                    None => self.bounds().await?,
                };
                swipe_points(text(a, "direction").unwrap_or_default(), &area)
                    .ok_or("swipe needs from/to [x, y] or direction up|down|left|right")?
            }
        };
        let seconds = number(a, "duration").unwrap_or_else(|| ((to.0 - from.0).hypot(to.1 - from.1) / 1000.0).max(0.25));
        self.drag(from, to, 0.0, seconds).await
    }

    async fn bounds(&mut self) -> Result<Frame> {
        match &self.last {
            Some(s) => Ok(s.bounds),
            None => Ok(self.read().await?.bounds),
        }
    }

    /// A point, or the centre of what a selector finds.
    async fn resolve_point(&mut self, spec: Option<&Value>, seconds: f64, what: &str) -> Result<(f64, f64)> {
        if let Some(p) = point(spec) {
            return Ok(p);
        }
        if let Some(m) = spec.and_then(Value::as_object) {
            if let (Some(x), Some(y)) = (number(m, "x"), number(m, "y")) {
                return Ok((x, y));
            }
            if has_selector(m) {
                return Ok(self.touch_target(seconds, |s| s.first(m)).await?.0);
            }
        }
        Err(format!("{what} needs x/y, an [x, y] point or a selector (label, id, …)"))
    }

    /// Launches (`arguments`: afresh, with them) or brings an app forward, and waits for its screen.
    async fn bring_up(&mut self, bundle: &str, arguments: Option<Vec<String>>, url: Option<&str>) -> Result<()> {
        self.last = None;
        if bundle == self.phone.home() {
            self.phone.press(Button::Home).await?;
            pause(0.5).await;
            self.stable_read(2.0).await?;
            return Ok(());
        }
        let started = Instant::now();
        let pid = match arguments {
            Some(arguments) => {
                let pid = self.phone.launch(bundle, &arguments).await?;
                self.arguments.insert(bundle.to_owned(), arguments);
                pid
            }
            None => self.phone.activate(bundle, url).await?,
        };
        let mut again = (self.phone.android() || self.phone.simulator()) && url.is_none();
        while self.phone.frontmost().await.ok() != Some(pid as i64) {
            if started.elapsed() >= Duration::from_secs(10) || crate::stopping() {
                return Err(format!("{bundle} did not come to the front (did it crash, or is the phone locked?)"));
            }
            // A prompt raised at launch is SpringBoard's, and in front of the app.
            let s = self.read().await?;
            // An Android app may show another's screen as its own.
            if self.phone.android() && started.elapsed() > Duration::from_millis(500) {
                let front = self.phone.frontmost().await? as u64;
                if self.phone.pids(bundle).await?.contains(&front) {
                    break;
                }
            }
            if s.springboard && s.alert().is_some() && !self.answer_prompt(&s).await? {
                break;
            }
            // A busy Android can lose a start that comes right after a stop.
            if again && started.elapsed() > Duration::from_secs(4) {
                again = false;
                // A locked Simulator wakes to its Home button.
                if self.phone.simulator() && self.phone.frontmost().await.is_ok_and(|f| f == 0 || s.springboard) {
                    self.phone.press(Button::Home).await?;
                    pause(1.0).await;
                }
                self.phone.activate(bundle, None).await?;
            }
            sleep(Duration::from_millis(100)).await;
        }
        self.front = Some((bundle.to_owned(), pid));
        // A tap during the app's zoom-in is lost.
        let zoom = Duration::from_millis(if self.phone.android() { 400 } else { 800 });
        sleep(zoom.saturating_sub(started.elapsed())).await;
        self.stable_read(2.0).await?;
        Ok(())
    }

    /// The app an action reads or touches comes to the front: only the app in front can be read.
    async fn use_app(&mut self, bundle: &str, kind: &str) -> Result<()> {
        self.current = bundle.to_owned();
        if bundle == self.phone.home() || matches!(kind, "launch" | "activate" | "terminate" | "press_button" | "open_url" | "screenshot" | "pause") {
            return Ok(());
        }
        let front = self.phone.frontmost().await?;
        if self.front.as_ref().is_some_and(|(known, pid)| known == bundle && *pid as i64 == front) {
            return Ok(());
        }
        if self.phone.pids(bundle).await?.contains(&(front as u64)) {
            self.front = Some((bundle.to_owned(), front as u64));
            return Ok(());
        }
        let s = self.read().await?;
        if s.springboard && s.alert().is_some() {
            return Ok(());
        }
        self.bring_up(bundle, None, None).await
    }

    // MARK: - Actions

    async fn execute(&mut self, a: &Action, index: usize) -> Result<Option<Value>> {
        if crate::stopping() {
            return Err("stopped".into());
        }
        // A step of the other platform.
        if text(a, "on").is_some_and(|p| p != self.phone.platform()) {
            return Ok(None);
        }
        take_failure();
        // Boxed: `perform` calls into itself for a few actions.
        let result = match Box::pin(self.perform(a, index)).await {
            Ok(r) => r,
            // Not there is fine; an iPhone that failed (the tap may have landed) is not.
            Err(e) if flag(a, "optional") && !take_failure() => return Ok(Some(json!({"optional_missing": true, "skipped": e}))),
            Err(e) => return Err(e),
        };
        let kind = text(a, "type").unwrap_or_default();
        let missing = result.as_ref().is_some_and(|r| r.get("optional_missing").is_some());
        if let Some(expected) = a.get("expect") {
            let selector = expected.as_object().ok_or(format!("step {index}: expect must be a selector object"))?;
            let seconds = number(a, "expect_timeout").unwrap_or(2.0);
            if !missing && self.until(seconds, |s| s.first(selector)).await.is_err() {
                return Err(format!("step {index}: expected {expected} after {kind}; visible labels: {:?}", self.labels));
            }
        }
        Ok(result)
    }

    async fn perform(&mut self, a: &Action, index: usize) -> Result<Option<Value>> {
        let kind = text(a, "type").ok_or(format!("action {index} has no type"))?;
        if let Some(bundle) = text(a, "app") {
            self.use_app(bundle, kind).await?;
        }
        if self.current.is_empty() {
            return Err("no current app: add \"app\" to the action".into());
        }
        let timeout = number(a, "timeout").unwrap_or(if flag(a, "optional") { 2.0 } else { 6.0 });
        // What an `expect` waits for needs no pause before it.
        let post = number(a, "post_delay").unwrap_or(if a.contains_key("expect") { 0.0 } else { 0.15 });
        let at = number(a, "x").zip(number(a, "y"));
        let label = || {
            a.get("label").or_else(|| a.get("label_contains")).or_else(|| a.get("id")).map_or("selector".into(), plain)
        };
        let name = || text(a, "name").map_or_else(|| format!("step-{index:02}"), str::to_owned);
        let current = self.current.clone();

        match kind {
            "launch" => {
                let arguments = match a.get("launch_arguments") {
                    Some(given) => strings(Some(given)),
                    None => self.arguments.get(&current).cloned().unwrap_or_default(),
                };
                self.bring_up(&current, Some(arguments), None).await?;
            }
            "activate" => self.bring_up(&current, None, None).await?,
            "terminate" => {
                self.last = None;
                self.phone.terminate(&current).await?;
            }
            "wait" => {
                self.until(timeout, |s| s.first(a)).await?;
            }
            "wait_absent" => {
                if self.until(timeout, |s| (s.complete && s.first(a).is_none()).then_some(())).await.is_err() {
                    let why = if self.last.as_ref().is_some_and(|s| s.first(a).is_none()) {
                        "cannot be proved absent (the screen could not be read whole)"
                    } else {
                        "is still on screen"
                    };
                    return Err(format!("'{}' {why} after {timeout}s; visible labels: {:?}", label(), self.labels));
                }
            }
            "assert_absent" => {
                let deadline = Instant::now() + span(number(a, "seconds").unwrap_or(3.0));
                loop {
                    let (s, ()) = self
                        .until(timeout, |s| (s.complete || s.first(a).is_some()).then_some(()))
                        .await
                        .map_err(|_| format!("'{}' cannot be proved absent: the screen could not be read whole", label()))?;
                    if s.first(a).is_some() {
                        return Err(format!("'{}' appeared while asserting absence; visible labels: {:?}", label(), self.labels));
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    pause(0.2).await;
                }
            }
            "wait_change" => return self.wait_change(a, timeout).await.map(Some),
            "long_press" | "double_tap" if at.is_some() => {
                self.touch_as(kind, at.expect("checked"), a).await?;
                pause(post).await;
            }
            "tap_label" | "long_press" | "double_tap" => {
                if !["label", "label_contains", "id"].iter().any(|k| a.contains_key(*k)) {
                    return Err(format!("{kind} needs 'label' or 'id' in action {index}"));
                }
                let explicit = a.contains_key("element_type");
                let mut selector = a.clone();
                selector.entry("element_type").or_insert(json!("Button"));
                let find = |s: &Screen| s.tap_target(&selector, explicit);
                if flag(a, "optional") && find(&self.read().await?).is_none() {
                    return Ok(Some(json!({"optional_missing": true})));
                }
                let (p, found) = match self.touch_target(timeout, find).await {
                    Ok(t) => t,
                    Err(e) => return Err(e + &self.type_hint(&selector)),
                };
                self.touch_as(kind, p, a).await?;
                pause(post).await;
                let wanted = text(&selector, "element_type").unwrap_or_default();
                if !type_matches(found, wanted) {
                    return Ok(Some(json!({"fallback_type": found})));
                }
            }
            "tap_first" => {
                let sort = strings(a.get("sort"));
                let keys: Vec<&str> =
                    if sort.is_empty() { vec!["y", "x"] } else { sort.iter().map(String::as_str).collect() };
                let (p, _) = self.touch_target(timeout, |s| s.all(a, &keys).first().copied()).await?;
                self.tap(p).await?;
                pause(post).await;
            }
            "tap_nearest" => self.tap_nearest(a, timeout, post).await?,
            "tap_point" => {
                self.tap(at.ok_or(format!("tap_point needs x and y in action {index}"))?).await?;
                pause(post).await;
            }
            "swipe" => {
                let area = if has_selector(a) {
                    let (s, i) = self.target(timeout, |s| s.first(a)).await?;
                    Some(s.nodes[i].frame)
                } else {
                    None
                };
                self.swipe(a, area).await?;
                pause(post).await;
            }
            "scroll_to" => self.scroll_to(a, &label()).await?,
            "drag" => {
                let from = self.resolve_point(a.get("from"), timeout, "drag").await?;
                let to = self.resolve_point(a.get("to"), timeout, "drag").await?;
                let hold = number(a, "hold").unwrap_or(0.6);
                self.drag(from, to, hold, number(a, "duration").unwrap_or(0.8)).await?;
                pause(post).await;
            }
            "back" if self.phone.android() => {
                self.touching();
                self.phone.android_key(ANDROID_BACK).await?;
                pause(post).await;
            }
            "edge_swipe" | "back" => {
                let edge = if kind == "back" { "left" } else { text(a, "edge").unwrap_or("left") };
                let bounds = self.bounds().await?;
                let (from, to) =
                    edge_points(edge, number(a, "at").unwrap_or(0.5), number(a, "distance").unwrap_or(0.8), &bounds)
                        .ok_or(format!("edge must be left, right, top or bottom in action {index}"))?;
                // Before iOS 26 a screen still sliding in takes no swipe back.
                if self.phone.simulator() {
                    pause(0.5).await;
                }
                self.drag(from, to, 0.0, number(a, "duration").unwrap_or(0.35)).await?;
                pause(post).await;
            }
            "pull_to_refresh" => {
                let f = if has_selector(a) {
                    let (s, i) = self.target(timeout, |s| s.first(a)).await?;
                    s.nodes[i].frame
                } else {
                    self.bounds().await?
                };
                let x = f.mid().0;
                self.drag((x, f.y + f.h * 0.25), (x, f.y + f.h * 0.75), 0.0, 1.0).await?;
                pause(post.max(1.0)).await;
            }
            "type_text" => {
                let wanted = text(a, "text").ok_or("type_text needs text")?;
                if has_selector(a) {
                    self.focus(a, timeout).await?;
                    if flag(a, "clear") {
                        self.clear_focused().await?;
                    }
                } else {
                    self.require_focus(kind).await?;
                }
                let before = self.typed();
                self.touching();
                self.phone.type_text(wanted).await?;
                // A screen still opening loses the keys: a field that stays as it was took none of them.
                if self.phone.android() && before.is_some() && !wanted.is_empty() {
                    let changed = self.until(1.0, |s| (s.focused_field().map(|f| f.value.clone()) != before).then_some(()));
                    if changed.await.is_err() {
                        self.touching();
                        self.phone.type_text(wanted).await?;
                    }
                }
                pause(post).await;
            }
            "clear_text" => {
                if has_selector(a) {
                    self.focus(a, timeout).await?;
                } else if self.read().await?.focused_field().is_none() {
                    let field = json!({"element_type": "TextField"});
                    self.focus(field.as_object().expect("an object"), timeout).await?;
                }
                self.clear_focused().await?;
                pause(post).await;
            }
            "press_key" => {
                let (key, modifiers) = pressed_key(text(a, "key").unwrap_or_default()).ok_or(format!(
                    "key must be one character or delete, down, end, escape, f1-f12, forward_delete, home, left, page_down, page_up, return, right, space, tab or up in action {index}"
                ))?;
                self.require_focus(kind).await?;
                self.touching();
                for _ in 0..(number(a, "count").unwrap_or(1.0) as usize).max(1) {
                    self.phone.key(key, &modifiers).await?;
                }
                pause(post).await;
            }
            "key_combo" => {
                let modifiers: Option<Vec<u64>> = strings(a.get("modifiers"))
                    .iter()
                    .map(|m| match m.as_str() {
                        "control" => Some(0xE0),
                        "shift" => Some(0xE1),
                        "option" => Some(0xE2),
                        "command" => Some(0xE3),
                        _ => None,
                    })
                    .collect();
                let modifiers = modifiers
                    .filter(|m| !m.is_empty())
                    .ok_or(format!("modifiers must be a list of command, control, option, shift in action {index}"))?;
                let name = text(a, "key").unwrap_or_default();
                let mut chars = name.chars();
                let key = named_key(name)
                    .or_else(|| chars.next().filter(|_| chars.next().is_none()).and_then(ascii_to_usage).map(|(u, _)| u))
                    .ok_or(format!("key must be one character or a press_key name in action {index}"))?;
                self.require_focus(kind).await?;
                self.touching();
                self.phone.key(key, &modifiers).await?;
                pause(post).await;
            }
            "dismiss_keyboard" => {
                let s = self.read().await?;
                if !s.keyboard_up() {
                    return Ok(None);
                }
                if let Some(button) = text(a, "button") {
                    let selector = json!({"label": button, "element_type": "Button"});
                    let selector = selector.as_object().expect("an object");
                    let (p, _) = self.touch_target(timeout, |s| s.first(selector)).await?;
                    self.tap(p).await?;
                    pause(0.4).await;
                } else {
                    // The first Return can be spent accepting an autocorrect suggestion.
                    for _ in 0..3 {
                        self.touching();
                        if self.phone.android() {
                            // With the keyboard up, Back only hides it; Return would send a form.
                            self.phone.android_key(ANDROID_BACK).await?;
                        } else {
                            self.phone.key(0x28, &[]).await?;
                        }
                        pause(0.4).await;
                        if !self.read().await?.keyboard_up() {
                            break;
                        }
                    }
                }
                if self.read().await?.keyboard_up() {
                    return Err("the keyboard is still up; name the field's dismiss button with \"button\"".into());
                }
            }
            "set_switch" => {
                let on = a.get("on").and_then(Value::as_bool).ok_or("set_switch needs on: true or false")?;
                return self.set_switch(a, on, timeout, post).await.map(Some);
            }
            "tap_alert" => {
                let button = text(a, "button").ok_or("tap_alert needs button")?;
                let system = flag(a, "system");
                let find = |s: &Screen| {
                    let (_, buttons) = s.alert()?;
                    buttons.into_iter().find(|i| {
                        s.nodes[*i].label == button && (!system || s.springboard || s.nodes[*i].overlay)
                    })
                };
                let p = match self.target(timeout, find).await {
                    Ok((s, i)) => s.nodes[i].frame.mid(),
                    Err(_) => {
                        return Err(format!("no alert with a '{button}' button after {timeout}s; visible labels: {:?}", self.labels));
                    }
                };
                self.tap(p).await?;
                pause(post).await;
            }
            "assert_value" => {
                let attribute = text(a, "attribute").unwrap_or("value");
                if !matches!(attribute, "value" | "label") {
                    return Err("attribute must be value or label".into());
                }
                check_text("", a)?;
                let mut complaint = String::new();
                let ok = self
                    .until(timeout, |s| {
                        let Some(i) = s.first(a) else {
                            complaint = "no node matched the selector".into();
                            return None;
                        };
                        let n = &s.nodes[i];
                        match check_text(if attribute == "label" { &n.label } else { &n.value }, a) {
                            Ok(None) => Some(()),
                            Ok(Some(f)) => {
                                complaint = format!("{attribute} {f}");
                                None
                            }
                            Err(e) => {
                                complaint = e;
                                None
                            }
                        }
                    })
                    .await;
                if let Err(e) = ok {
                    let complaint = if complaint.is_empty() { e } else { complaint };
                    return Err(format!("{complaint} after {timeout}s; visible labels: {:?}", self.labels));
                }
            }
            "assert_count" => {
                if !["count", "min", "max"].iter().any(|k| a.contains_key(*k)) {
                    return Err("assert_count needs count, min or max".into());
                }
                let mut seen = 0;
                let ok = self
                    .until(timeout, |s| {
                        // A text nested in containers with its frame counts once.
                        let frames: std::collections::HashSet<[i64; 4]> =
                            s.all(a, &["y", "x"]).into_iter().map(|i| s.nodes[i].frame.key()).collect();
                        seen = frames.len();
                        let whole = s.complete || !(a.contains_key("max") || a.contains_key("count"));
                        (whole && count_failure(seen, a).is_none()).then_some(())
                    })
                    .await;
                if ok.is_err() {
                    let why = count_failure(seen, a).unwrap_or("the screen could not be read whole".into());
                    return Err(format!("{seen} nodes matched, {why} after {timeout}s; visible labels: {:?}", self.labels));
                }
                return Ok(Some(json!({"count": seen})));
            }
            "pause" => {
                self.last = None;
                let end = Instant::now() + span(number(a, "seconds").unwrap_or(1.0));
                while !crate::stopping() && Instant::now() < end {
                    pause((end - Instant::now()).as_secs_f64().min(2.0)).await;
                    self.phone.keep_awake().await;
                }
                take_failure();
            }
            "screenshot" => {
                let name = name();
                if !self.prompts.is_empty() {
                    let deadline = Instant::now() + Duration::from_secs(8);
                    loop {
                        let s = self.read().await?;
                        if !self.answer_prompt(&s).await? || Instant::now() >= deadline {
                            break;
                        }
                    }
                }
                if a.get("stable").and_then(Value::as_bool) == Some(false) {
                    self.capture(&name).await?;
                    return Ok(Some(json!({"screenshot": name})));
                }
                let limit = number(a, "stable_timeout").unwrap_or(3.0);
                let ratio = number(a, "stable_ratio").unwrap_or(0.005);
                let stable = self.capture_stable(&name, limit, ratio).await?;
                return Ok(Some(json!({"screenshot": name, "stable": stable})));
            }
            "dump" => {
                let (s, ()) = self.until(timeout, |_| Some(())).await?;
                return Ok(Some(json!({"name": name(), "labels": s.labels(), "nodes": s.listing()})));
            }
            "press_button" if self.phone.android() && matches!(text(a, "button"), Some("back" | "recents")) => {
                self.touching();
                let code = if text(a, "button") == Some("back") { ANDROID_BACK } else { ANDROID_RECENTS };
                self.phone.android_key(code).await?;
                pause(post.max(0.5)).await;
            }
            "press_button" => {
                let button = match text(a, "button") {
                    Some("home") => Button::Home,
                    Some("volume_up") => Button::VolumeUp,
                    Some("volume_down") => Button::VolumeDown,
                    other => return Err(format!("button '{}' is not available on this phone in action {index}", other.unwrap_or(""))),
                };
                self.touching();
                self.phone.press(button).await?;
                if button == Button::Home {
                    self.current = self.phone.home().into();
                }
                pause(post.max(0.5)).await;
            }
            "open_url" => {
                let url = text(a, "url").ok_or(format!("open_url needs a url in action {index}"))?;
                let bundle = self.phone.app_for_url(url).await?;
                self.bring_up(&bundle, None, Some(url)).await?;
            }
            "orientation" | "pinch" | "two_finger_tap" | "two_finger_drag" | "set_slider" | "set_picker" | "set_clipboard" | "assert_clipboard" | "set_location" | "set_appearance" => return Box::pin(self.iphone_step(kind, a, index, timeout, post)).await,
            kind => return Err(format!("action type '{kind}' is not available")),
        }
        Ok(None)
    }

    // MARK: - What only an iPhone over USB takes

    /// The frame a selector finds, or the whole screen without one.
    async fn area(&mut self, a: &Action, timeout: f64) -> Result<Frame> {
        if has_selector(a) {
            let (s, i) = self.target(timeout, |s| s.first(a)).await?;
            Ok(s.nodes[i].frame)
        } else {
            self.bounds().await
        }
    }

    /// The node `selector` finds, with `element_type` as given or `kind` (the `index`-th of that type, by x then y,
    /// when nothing else is given), and its centre and value.
    async fn control(&mut self, a: &Action, kind: &str, timeout: f64) -> Result<((f64, f64), String)> {
        let mut selector = a.clone();
        selector.entry("element_type").or_insert(json!(kind));
        let own = ["label", "label_contains", "id", "value"].iter().any(|k| a.contains_key(*k));
        let nth = number(a, "index").unwrap_or(0.0).max(0.0) as usize;
        let (s, i) = self
            .target(timeout, |s| if own { s.first(&selector) } else { s.all(&selector, &["x", "y"]).get(nth).copied() })
            .await
            .map_err(|_| format!("no {kind} on screen after {timeout}s; visible labels: {:?}", self.labels))?;
        Ok((s.nodes[i].frame.mid(), s.nodes[i].value.clone()))
    }

    async fn iphone_step(&mut self, kind: &str, a: &Action, index: usize, timeout: f64, post: f64) -> Result<Option<Value>> {
        self.phone.iphone(kind)?;
        let mut result = None;
        match kind {
            "pinch" => {
                let scale = number(a, "scale").unwrap_or(2.0);
                if !(scale.is_finite() && scale > 0.0) {
                    return Err(format!("pinch scale must be above 0 in action {index}"));
                }
                let f = self.area(a, timeout).await?;
                let paths = pinch_paths(&f, scale);
                self.touching();
                self.phone.iphone(kind)?.fingers(&paths, number(a, "duration").unwrap_or(0.6)).await?;
            }
            "two_finger_tap" => {
                if !has_selector(a) {
                    return Err(format!("two_finger_tap needs a selector or element_type (Map, ScrollView, WebView, Image) in action {index}"));
                }
                let (x, y) = self.area(a, timeout).await?.mid();
                let paths = [((x - 20.0, y), (x - 20.0, y)), ((x + 20.0, y), (x + 20.0, y))];
                self.touching();
                for i in 0..(number(a, "taps").unwrap_or(1.0) as usize).max(1) {
                    if i > 0 {
                        sleep(Duration::from_millis(120)).await;
                    }
                    self.phone.iphone(kind)?.fingers(&paths, 0.06).await?;
                }
            }
            "two_finger_drag" => {
                let f = self.area(a, timeout).await?;
                let paths = two_finger_paths(&f, number(a, "dy").unwrap_or(-0.25), number(a, "spread").unwrap_or(60.0), number(a, "at").unwrap_or(0.5));
                self.touching();
                self.phone.iphone(kind)?.fingers(&paths, number(a, "duration").unwrap_or(0.6)).await?;
            }
            "set_slider" => {
                let percent = number(a, "percent")
                    .or_else(|| number(a, "value").map(|v| v * 100.0))
                    .filter(|p| (0.0..=100.0).contains(p))
                    .ok_or("set_slider needs percent 0-100 (or value 0-1)")?;
                // `value` is the position wanted, not what the slider shows now.
                let mut selector = a.clone();
                selector.remove("value");
                return Box::pin(self.set_slider(&selector, percent, timeout)).await.map(Some);
            }
            "set_picker" => {
                let option = text(a, "option")
                    .or_else(|| text(a, "value"))
                    .ok_or(format!("set_picker needs option (the row text) in action {index}"))?
                    .to_owned();
                let mut selector = a.clone();
                // `value` is the row wanted, not what the wheel shows now.
                selector.remove("value");
                return Box::pin(self.set_picker(&selector, &option, timeout)).await.map(Some);
            }
            "orientation" => {
                let wanted = text(a, "value").or_else(|| text(a, "orientation")).unwrap_or_default();
                self.touching();
                let locked = self.phone.iphone(kind)?.orient(wanted).await?;
                if locked {
                    result = Some(json!({"note": "Orientation Lock is on: the screen stays upright"}));
                }
                pause(post.max(0.5)).await;
                return Ok(result);
            }
            "set_appearance" => {
                let dark = match text(a, "appearance") {
                    Some("dark") => true,
                    Some("light") => false,
                    _ => return Err("appearance must be light or dark".into()),
                };
                self.touching();
                self.phone.iphone(kind)?.set_dark(dark).await?;
            }
            "set_clipboard" => self.phone.iphone(kind)?.set_clipboard(text(a, "text").unwrap_or_default()).await?,
            "assert_clipboard" => {
                check_text("", a)?;
                let found = self.phone.iphone(kind)?.clipboard().await?;
                if let Some(failure) = check_text(&found, a)? {
                    return Err(format!("clipboard {failure}"));
                }
            }
            "set_location" => {
                let at = if flag(a, "clear") {
                    None
                } else {
                    Some(number(a, "latitude").zip(number(a, "longitude")).ok_or("set_location needs latitude and longitude, or clear: true")?)
                };
                self.phone.iphone(kind)?.simulate_location(at).await?;
            }
            _ => return Err(format!("action type '{kind}' is not available")),
        }
        pause(post).await;
        Ok(result)
    }

    /// Steps the slider until it shows `percent`, ± `tolerance` (by default 2, or the nearest of its steps).
    async fn set_slider(&mut self, a: &Action, percent: f64, timeout: f64) -> Result<Value> {
        let explicit = number(a, "tolerance");
        let (p, mut value) = Box::pin(self.control(a, "Slider", timeout)).await?;
        let mut before: Option<f64> = None;
        for _ in 0..60 {
            let now = slider_percent(&value).ok_or(format!("the slider shows '{value}', not a percent or a fraction"))?;
            if (now - percent).abs() <= explicit.unwrap_or(2.0) + 1e-9 {
                return Ok(json!({"value": value}));
            }
            // Gone past it: the last two values are the nearest the slider's steps come.
            if let Some(b) = before.filter(|b| (percent - b).signum() != (percent - now).signum()) {
                if explicit.is_some() {
                    return Err(format!("the slider moves in steps of {:.0}%: it shows {value}, not {percent}%", (now - b).abs()));
                }
                if (b - percent).abs() < (now - percent).abs() {
                    self.touching();
                    Box::pin(self.phone.iphone("set_slider")?.step(p, b > now)).await?;
                    pause(0.15).await;
                    value = Box::pin(self.control(a, "Slider", timeout)).await?.1;
                }
                return Ok(json!({"value": value}));
            }
            self.touching();
            Box::pin(self.phone.iphone("set_slider")?.step(p, percent > now)).await?;
            pause(0.15).await;
            let next = Box::pin(self.control(a, "Slider", timeout)).await?.1;
            if next == value {
                return Err(format!("the slider stays at {value}: it takes no step toward {percent}%"));
            }
            before = Some(now);
            value = next;
        }
        Err(format!("the slider did not reach {percent}%; it shows {value}"))
    }

    /// Steps the wheel a row at a time, down its list and then up it, until it shows `option`.
    async fn set_picker(&mut self, a: &Action, option: &str, timeout: f64) -> Result<Value> {
        let (p, mut shown) = Box::pin(self.control(a, "PickerWheel", timeout)).await?;
        let mut seen = vec![shown.clone()];
        for up in [true, false] {
            for _ in 0..200 {
                if picker_shows(&shown, option) {
                    return Ok(json!({"value": shown}));
                }
                self.touching();
                Box::pin(self.phone.iphone("set_picker")?.step(p, up)).await?;
                pause(0.3).await;
                let (_, next) = Box::pin(self.control(a, "PickerWheel", timeout)).await?;
                // The end of the list: the wheel stays.
                if next == shown {
                    break;
                }
                shown = next;
                seen.push(shown.clone());
            }
        }
        seen.dedup();
        Err(format!("the wheel has no row '{option}'; it showed {seen:?}"))
    }

    async fn touch_as(&mut self, kind: &str, p: (f64, f64), a: &Action) -> Result<()> {
        self.touching();
        match kind {
            "long_press" => self.phone.long_press(p, number(a, "duration").unwrap_or(1.0)).await,
            "double_tap" => self.phone.double_tap(p).await,
            _ => self.phone.tap(p).await,
        }
    }

    /// The types a text that was not found as one type has on screen.
    fn type_hint(&self, selector: &Action) -> String {
        let Some(s) = &self.last else { return String::new() };
        let mut types: Vec<&str> = s.all(&without_type(selector), &["y"]).into_iter().map(|i| s.nodes[i].kind).collect();
        types.sort_unstable();
        types.dedup();
        if types.is_empty() {
            return String::new();
        }
        format!("; that text is on screen as {}: set element_type to one of them", types.join(", "))
    }

    async fn scroll_to(&mut self, a: &Action, label: &str) -> Result<()> {
        let limit = number(a, "max_swipes").unwrap_or(6.0) as usize;
        // A slow finger: a fast one flings the list past what is looked for.
        let way = json!({"direction": text(a, "direction").unwrap_or("up"), "duration": if self.phone.android() { 0.5 } else { 1.0 }});
        let way = way.as_object().expect("an object");
        let (mut swipes, mut still) = (0, 0);
        let mut previous = Vec::new();
        loop {
            let s = self.read().await?;
            // A row under a floating bar is not there yet: nothing could tap it.
            if s.all(a, &["y", "x"]).into_iter().any(|i| s.touch_point(i).is_some()) {
                return Ok(());
            }
            let layout: Vec<(String, [i64; 4])> =
                s.nodes.iter().map(|n| (n.label.clone(), n.frame.key())).collect();
            still = if layout == previous { still + 1 } else { 0 };
            previous = layout;
            if swipes >= limit || still >= 2 {
                let end = if still >= 2 { "; the screen stopped moving (end of the list)" } else { "" };
                return Err(format!("'{label}' not found after {swipes} swipes{end}; visible labels: {:?}", self.labels));
            }
            self.swipe(way, None).await?;
            // The list coasts after the finger lifts: what is in reach now may not be in a moment.
            self.stable_read(2.0).await?;
            swipes += 1;
        }
    }

    async fn tap_nearest(&mut self, a: &Action, timeout: f64, post: f64) -> Result<()> {
        let selector = |k: &str| a.get(k).and_then(Value::as_object);
        let (Some(target), Some(anchor)) = (selector("target"), selector("anchor")) else {
            return Err("tap_nearest needs target and anchor selectors".into());
        };
        let axis = text(a, "axis").unwrap_or("y");
        let nearest = |s: &Screen| -> Option<usize> {
            let anchors: std::collections::HashSet<i64> =
                s.all(anchor, &["y", "x"]).into_iter().map(|i| s.axis(i, axis).round() as i64).collect();
            let [at] = anchors.into_iter().collect::<Vec<i64>>()[..] else { return None };
            s.all(target, &["y", "x"]).into_iter().min_by(|x, y| {
                let far = |i: usize| (s.axis(i, axis) - at as f64).abs();
                far(*x).partial_cmp(&far(*y)).unwrap_or(std::cmp::Ordering::Equal)
            })
        };
        let failed = |e: String| format!("tap_nearest requires one anchor and at least one target: {e}");
        let (p, _) = self.touch_target(timeout, nearest).await.map_err(failed)?;
        self.tap(p).await?;
        pause(post).await;
        let Some(success) = selector("success") else { return Ok(()) };
        let dismissals: Vec<Action> = match a.get("dismiss") {
            Some(Value::Array(l)) => l.iter().filter_map(Value::as_object).cloned().collect(),
            Some(Value::Object(o)) => vec![o.clone()],
            _ => Vec::new(),
        };
        let (_, blocker) = self
            .until(timeout, |s| match s.first(success) {
                Some(_) => Some(None),
                None => dismissals.iter().find_map(|d| s.first(d)).map(|i| Some(s.nodes[i].frame.mid())),
            })
            .await?;
        let Some(blocker) = blocker else { return Ok(()) };
        self.tap(blocker).await?;
        pause(post).await;
        let (p, _) = self.touch_target(timeout, nearest).await.map_err(failed)?;
        self.tap(p).await?;
        pause(post).await;
        self.until(timeout, |s| s.first(success)).await?;
        Ok(())
    }

    async fn set_switch(&mut self, a: &Action, on: bool, timeout: f64, post: f64) -> Result<Value> {
        let is_switch = |s: &Screen, i: usize| {
            matches!(s.nodes[i].raw, "Switch" | "CheckBox") && matches!(s.nodes[i].value.as_str(), "0" | "1")
        };
        let find = |s: &Screen| {
            let named = s.all(a, &["y", "x"]);
            // Android's switch has no name: the text in its row has.
            named.iter().copied().find(|i| is_switch(s, *i)).or_else(|| {
                named.iter().find_map(|i| s.in_same_row(*i, |j| is_switch(s, j)))
            })
        };
        let (s, i) = self.target(timeout, find).await?;
        let wanted = if on { "1" } else { "0" };
        if s.nodes[i].value == wanted {
            return Ok(json!({"toggled": false}));
        }
        let ((x, y), _) = self.touch_target(timeout, find).await?;
        let f = s.nodes[i].frame;
        // A SwiftUI Toggle spans its row and flips only when the switch itself is hit.
        self.tap((if f.w > 120.0 { f.x + f.w - 36.0 } else { x }, y)).await?;
        pause(post).await;
        if self.until(timeout, |s| find(s).filter(|i| s.nodes[*i].value == wanted)).await.is_err() {
            let state = if on { "on" } else { "off" };
            return Err(format!("switch did not turn {state}; visible labels: {:?}", self.labels));
        }
        Ok(json!({"toggled": true}))
    }

    async fn wait_change(&mut self, a: &Action, timeout: f64) -> Result<Value> {
        if !has_selector(a) {
            return Err("wait_change needs a selector (id, label_contains, element_type, frame)".into());
        }
        let reading = |s: &Screen| s.first(a).map(|i| format!("{}|{}", s.nodes[i].label, s.nodes[i].value));
        let (_, before) = self.until(timeout.min(6.0), reading).await?;
        let changed = self.until(timeout, |s| Some(reading(s)).filter(|now| now.as_ref() != Some(&before))).await;
        match changed {
            Ok((_, after)) => Ok(json!({"from": before, "to": after.unwrap_or("(gone)".into())})),
            Err(_) => Err(format!("'{before}' did not change within {timeout}s; visible labels: {:?}", self.labels)),
        }
    }

    // MARK: - Text

    /// What the field with the keyboard holds, as last read.
    fn typed(&self) -> Option<String> {
        self.last.as_ref()?.focused_field().map(|f| f.value.clone())
    }

    async fn require_focus(&mut self, kind: &str) -> Result<()> {
        // A field tapped just now may still be opening.
        if self.until(2.0, |s| (s.focused_field().is_some() || s.keyboard_up()).then_some(())).await.is_err() {
            return Err(format!("{kind} needs a focused field (tap it first); visible labels: {:?}", self.labels));
        }
        Ok(())
    }

    /// Taps the field near its trailing edge (the caret lands after its text), left of a button inside it.
    async fn focus(&mut self, a: &Action, timeout: f64) -> Result<()> {
        let field = |s: &Screen| {
            let all = s.all(a, &["y", "x"]);
            // A caption can carry the field's label.
            all.iter().copied().find(|i| type_matches(s.nodes[*i].kind, "TextField")).or(all.first().copied())
        };
        let (s, i) = self.target(timeout, field).await?;
        let f = s.nodes[i].frame;
        // The end, to type after what is there; an empty one may have an unlisted Dictate button at its end.
        let mut x = f.x + f.w * if s.nodes[i].value.is_empty() { 0.5 } else { 0.9 };
        for b in s.nodes.iter().filter(|n| n.kind == "Button" && n.frame.w < f.w / 2.0 && f.contains(n.frame.mid())) {
            x = x.min(b.frame.x.min(b.frame.mid().0 - 22.0) - 8.0);
        }
        self.tap((x.max(f.x + 4.0), f.mid().1)).await?;
        // The keyboard may be up for another field: what is typed must not go there.
        let tapped = Instant::now();
        let focused = self
            .until(2.5, |s| {
                let taken = s.all(a, &["y", "x"]).into_iter().any(|i| s.nodes[i].focused);
                let elsewhere = s.focused_field().is_some();
                let settled = tapped.elapsed() > Duration::from_millis(600);
                (taken || (settled && !elsewhere && s.keyboard_up())).then_some(())
            })
            .await;
        // A caption names the field beside it: the field that has the keyboard then has another name.
        let caption = s.nodes[i].kind == "StaticText";
        if focused.is_err() && !(caption && self.last.as_ref().is_some_and(|s| s.focused_field().is_some())) {
            return Err(format!("the field did not take the keyboard; visible labels: {:?}", self.labels));
        }
        Ok(())
    }

    async fn clear_focused(&mut self) -> Result<()> {
        self.touching();
        self.phone.key(0x04, &[0xE3]).await?; // Command-A
        self.phone.key(0x2A, &[]).await?;
        pause(0.15).await;
        // A secure field may refuse select-all: delete what is left one character at a time.
        let left = |s: &Screen| {
            s.focused_field().map(|f| f.value.clone()).filter(|v| {
                let placeholder = &s.focused_field().expect("just found").placeholder;
                !v.is_empty() && v != placeholder
            })
        };
        let Some(rest) = left(&self.read().await?) else { return Ok(()) };
        for _ in 0..rest.chars().count().min(200) {
            self.phone.key(0x2A, &[]).await?;
        }
        pause(0.15).await;
        match left(&self.read().await?) {
            // Some fields give no placeholder apart from their value: unchanged by that much deleting, it is one.
            Some(now) if now != rest => Err(format!("clear_text left '{now}' in the field")),
            Some(_) if self.last.as_ref().and_then(Screen::focused_field).is_some_and(|f| !f.placeholder.is_empty() || f.kind == "SecureTextField") => {
                Err("clear_text could not empty the field".into())
            }
            _ => Ok(()),
        }
    }

    // MARK: - Screenshots

    fn keep(&mut self, name: &str, png: &[u8]) {
        self.screenshots.push(json!({"name": name, "png": base64::engine::general_purpose::STANDARD.encode(png)}));
    }

    async fn capture(&mut self, name: &str) -> Result<()> {
        let png = self.phone.screenshot().await?;
        self.keep(name, &png);
        Ok(())
    }

    /// Shoots until two shots differ by at most `ratio`; whether they came to.
    async fn capture_stable(&mut self, name: &str, seconds: f64, ratio: f64) -> Result<bool> {
        let deadline = Instant::now() + span(seconds);
        let mut previous = self.phone.screenshot().await?;
        let mut stable = false;
        while !stable && Instant::now() < deadline {
            sleep(Duration::from_millis(100)).await;
            let now = self.phone.screenshot().await?;
            stable = changed_ratio(&previous, &now).is_some_and(|r| r <= ratio);
            previous = now;
        }
        self.keep(name, &previous);
        Ok(stable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(v: Value) -> Action {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn text_checks_say_why_they_fail() {
        assert_eq!(check_text("On", &action(json!({"equals": "On"}))), Ok(None));
        assert_eq!(
            check_text("On", &action(json!({"equals": "Off"}))),
            Ok(Some("is 'On', expected 'Off'".into()))
        );
        assert_eq!(check_text("42 km", &action(json!({"matches": "^\\d+ km$"}))), Ok(None));
        assert!(check_text("x", &action(json!({"matches": "("}))).is_err());
        assert!(check_text("x", &Action::new()).is_err());
    }

    #[test]
    fn the_list_of_actions_is_what_perform_answers() {
        let source = include_str!("flow.rs");
        let start = source.find("match kind {\n            \"launch\"").unwrap();
        let body = &source[start..start + source[start..].find("            kind => return Err").unwrap()];
        let arm = regex::Regex::new(r#"(?m)^            ((?:"\w+"(?: \| )?)+)(?: if [^\n]+)? =>"#).unwrap();
        let name = regex::Regex::new(r#""(\w+)""#).unwrap();
        let mut found: Vec<&str> = arm
            .captures_iter(body)
            .flat_map(|c| name.captures_iter(c.get(1).unwrap().as_str()).map(|n| n.get(1).unwrap().as_str()).collect::<Vec<_>>())
            .collect();
        found.sort_unstable();
        found.dedup();
        assert_eq!(found, ACTIONS);
    }

    #[test]
    fn counts_are_checked_against_every_bound() {
        assert_eq!(count_failure(2, &action(json!({"count": 2}))), None);
        assert_eq!(count_failure(0, &action(json!({"min": 1}))), Some("expected at least 1".into()));
        assert_eq!(count_failure(3, &action(json!({"max": 2}))), Some("expected at most 2".into()));
    }

    #[test]
    fn a_finger_moves_the_way_the_direction_says() {
        let screen = Frame { x: 0.0, y: 0.0, w: 400.0, h: 800.0 };
        let (from, to) = swipe_points("up", &screen).unwrap();
        assert!(from.1 > to.1 && from.0 == to.0);
        assert_eq!(edge_points("left", 0.5, 0.8, &screen), Some(((1.0, 400.0), (320.0, 400.0))));
        assert!(edge_points("middle", 0.5, 0.8, &screen).is_none());
    }

    #[test]
    fn identical_screenshots_have_not_changed() {
        assert_eq!(changed_ratio(b"same", b"same"), Some(0.0));
        assert_eq!(changed_ratio(b"not", b"png"), None);
    }

    #[test]
    fn fingers_pinch_and_drag_inside_the_target() {
        let f = Frame { x: 0.0, y: 100.0, w: 400.0, h: 600.0 };
        let gap = |p: [((f64, f64), (f64, f64)); 2], end: bool| {
            let (a, b) = if end { (p[0].1, p[1].1) } else { (p[0].0, p[1].0) };
            assert_eq!(a.1, b.1);
            b.0 - a.0
        };
        let out = pinch_paths(&f, 2.0);
        assert_eq!((gap(out, false), gap(out, true)), (80.0, 160.0));
        assert_eq!(out[0].0.1, 400.0);
        // Never wider than the target.
        assert_eq!(gap(pinch_paths(&f, 10.0), true), 360.0);
        let inn = pinch_paths(&f, 0.5);
        assert_eq!((gap(inn, false), gap(inn, true)), (240.0, 120.0));
        let up = two_finger_paths(&f, -0.25, 60.0, 0.5);
        assert_eq!(up[0], ((170.0, 475.0), (170.0, 325.0)));
        assert_eq!(up[1].0.0 - up[0].0.0, 60.0);
    }

    #[test]
    fn sliders_and_wheels_are_read_as_they_say() {
        assert_eq!(slider_percent("50%"), Some(50.0));
        assert_eq!(slider_percent(" 0.25 "), Some(25.0));
        assert_eq!(slider_percent("7"), None);
        assert!(picker_shows("June", "June") && picker_shows("June 2026", "June") && !picker_shows("July", "Ju"));
    }

    #[test]
    fn press_key_takes_the_keyboard_s_keys() {
        assert_eq!(pressed_key("return"), Some((0x28, vec![])));
        assert_eq!(pressed_key("f1"), Some((0x3A, vec![])));
        assert_eq!(pressed_key("f12"), Some((0x45, vec![])));
        assert_eq!(pressed_key("home").map(|k| k.0), Some(0x4A));
        assert_eq!(pressed_key("a"), Some((0x04, vec![])));
        assert_eq!(pressed_key("A"), Some((0x04, vec![0xE1])));
        assert_eq!(pressed_key("f13"), None);
        assert_eq!(pressed_key("ab"), None);
    }

    #[test]
    fn the_closing_read_is_skipped_after_a_step_that_read() {
        assert!(ends_with_read(&action(json!({"type": "wait"}))));
        assert!(!ends_with_read(&action(json!({"type": "tap_label"}))));
    }
}
