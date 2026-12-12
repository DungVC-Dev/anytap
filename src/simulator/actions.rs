//! The steps of a flow.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

use super::build::{required, required_text};
use super::device::{APPEARANCES, motion_ratio};
use super::{REUSE, Sim, duo, nodes, proc};
use crate::phone::Result;
use crate::screen::Frame;

const GESTURES: [&str; 16] = [
    "tap_label",
    "tap_first",
    "tap_nearest",
    "tap_point",
    "swipe",
    "scroll_to",
    "long_press",
    "double_tap",
    "drag",
    "edge_swipe",
    "back",
    "pull_to_refresh",
    "set_switch",
    "set_slider",
    "set_picker",
    "tap_alert",
];
/// What, besides [`GESTURES`], the screen map keeps as a way from one screen to the next.
const MOVES: [&str; 17] = [
    "type_text",
    "launch",
    "activate",
    "terminate",
    "open_url",
    "pinch",
    "rotate",
    "orientation",
    "press_key",
    "press_button",
    "shake",
    "two_finger_tap",
    "two_finger_drag",
    "key_combo",
    "clear_text",
    "dismiss_keyboard",
    "duo",
];
const IPHONE_ONLY: [(&str, &str); 5] = [
    ("pinch", "it needs two fingers and AXe has one"),
    ("rotate", "it needs two fingers and AXe has one"),
    ("orientation", "the Simulator has no command to rotate the device"),
    ("two_finger_tap", "it needs two fingers and AXe has one"),
    ("two_finger_drag", "it needs two fingers and AXe has one"),
];
/// USB HID key codes.
const KEYS: [(&str, u32); 11] = [
    ("delete", 42),
    ("backspace", 42),
    ("return", 40),
    ("enter", 40),
    ("tab", 43),
    ("escape", 41),
    ("space", 44),
    ("right", 79),
    ("left", 80),
    ("down", 81),
    ("up", 82),
];
const MODIFIERS: [(&str, u32); 4] = [("control", 224), ("shift", 225), ("option", 226), ("command", 227)];
const BUTTONS: [(&str, &str); 5] =
    [("home", "home"), ("lock", "lock"), ("side", "side-button"), ("siri", "siri"), ("apple_pay", "apple-pay")];
const STATUS_BAR: [(&str, &str); 9] = [
    ("time", "--time"),
    ("data_network", "--dataNetwork"),
    ("wifi_mode", "--wifiMode"),
    ("wifi_bars", "--wifiBars"),
    ("cellular_mode", "--cellularMode"),
    ("cellular_bars", "--cellularBars"),
    ("operator_name", "--operatorName"),
    ("battery_state", "--batteryState"),
    ("battery_level", "--batteryLevel"),
];
const SETTLE: f64 = 2.5;
const MAX_POST_DELAY: f64 = 10.0;
/// Like a tap, a key is dropped when AXe exits right after it, and also as the first thing after another session
/// typed: on Xcode 27.0 a batch with a sleep at both ends worked 5 times of 5, a lone key none.
const KEY_SLEEP: &str = "sleep 0.3";
/// iOS 27's switch flips only for a touch held this long; AXe's taps do nothing.
const SWITCH_PRESS: &str = "0.3";
/// A shorter press is dropped under Device Hub.
const BUTTON_PRESS: f64 = 0.3;
const DISMISS_ATTEMPTS: u32 = 3;
const SLIDER_CORRECTIONS: u32 = 3;
/// A slider's thumb is some 28 points wide: its centre travels that much less than the track.
const THUMB_INSET: f64 = 14.0;

type Point = (f64, f64);

fn number(a: &Value, key: &str, default: f64) -> Result<f64> {
    a.get(key).map_or(Ok(default), proc::float)
}

fn whole(a: &Value, key: &str, default: i64) -> Result<i64> {
    Ok(number(a, key, default as f64)?.trunc() as i64)
}

fn flag(a: &Value, key: &str) -> bool {
    a.get(key).is_some_and(proc::truthy)
}

/// Where an action is, in its errors.
fn at(index: usize) -> String {
    format!("action {index}")
}

fn pair(v: &Value) -> Option<Result<Point>> {
    let [x, y] = v.as_array().map(Vec::as_slice)? else { return None };
    Some(proc::float(x).and_then(|x| Ok((x, proc::float(y)?))))
}

fn key_code(key: &Value) -> Result<u32> {
    let name = proc::plain(key).to_lowercase();
    if let Some((_, code)) = KEYS.iter().find(|(n, _)| *n == name) {
        return Ok(*code);
    }
    match name.as_bytes() {
        [c @ b'a'..=b'z'] => Ok(4 + u32::from(c - b'a')),
        [b'0'] => Ok(39),
        [c @ b'1'..=b'9'] => Ok(29 + u32::from(c - b'0')),
        _ => {
            let names = KEYS.map(|(n, _)| n).join(", ");
            Err(format!("key must be one of {names}, a letter or a digit, not {}", proc::quoted(&proc::plain(key))))
        }
    }
}

/// A word of a shell's command line.
fn shell_word(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !text.is_empty() && text.chars().all(safe) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// A swipe from just inside an edge: the back swipe, Control Center (top, at 0.9), going home (bottom).
fn edge_points(edge: &str, at: f64, distance: f64, s: &Frame) -> Result<(Point, Point)> {
    let (along_x, along_y) = (s.x + s.w * at, s.y + s.h * at);
    let (from, to) = match edge {
        "left" => ((s.x + 1.0, along_y), (s.x + s.w * distance, along_y)),
        "right" => ((s.x + s.w - 1.0, along_y), (s.x + s.w * (1.0 - distance), along_y)),
        "top" => ((along_x, s.y + 1.0), (along_x, s.y + s.h * distance)),
        "bottom" => ((along_x, s.y + s.h - 1.0), (along_x, s.y + s.h * (1.0 - distance))),
        _ => return Err(format!("edge must be left, right, top or bottom, not {}", proc::quoted(edge))),
    };
    let near = |(x, y)| (proc::rounded(x, 2), proc::rounded(y, 2));
    Ok((near(from), near(to)))
}

/// A swipe's two points, or the way the finger goes ("up" scrolls the content down) across `area`.
fn swipe_points(a: &Value, area: Frame, index: usize) -> Result<(Point, Point)> {
    let wrong = || format!("action {index}: swipe needs from/to or direction up|down|left|right");
    let Some(direction) = a.get("direction") else {
        let point = |key: &str| pair(required(a, key, &at(index))?).ok_or_else(wrong)?;
        return Ok((point("from")?, point("to")?));
    };
    let Frame { x, y, w, h } = area;
    let (mid_x, mid_y) = (x + w / 2.0, y + h / 2.0);
    let (top, bottom, left, right) = (y + h * 0.3, y + h * 0.7, x + w * 0.2, x + w * 0.8);
    if w == 0.0 || h == 0.0 {
        return Err(wrong());
    }
    match direction.as_str().unwrap_or_default() {
        "up" => Ok(((mid_x, bottom), (mid_x, top))),
        "down" => Ok(((mid_x, top), (mid_x, bottom))),
        "left" => Ok(((right, mid_y), (left, mid_y))),
        "right" => Ok(((left, mid_y), (right, mid_y))),
        _ => Err(wrong()),
    }
}

/// Why `actual` fails a step's `equals`, `not_equals`, `contains` or `matches`; `None`: it passes.
fn check_text(actual: &str, a: &Value, context: &str) -> Result<Option<String>> {
    let mut checks = 0;
    for key in ["equals", "not_equals", "contains", "matches"] {
        let Some(expected) = a.get(key).map(proc::plain) else { continue };
        checks += 1;
        let failure = match key {
            "equals" if actual != expected => format!("is '{actual}', expected '{expected}'"),
            "not_equals" if actual == expected => format!("is still '{actual}'"),
            "contains" if !actual.contains(&expected) => format!("is '{actual}', expected it to contain '{expected}'"),
            "matches" if !regex::Regex::new(&expected).map_err(|e| format!("{context}: {e}"))?.is_match(actual) => {
                format!("is '{actual}', expected it to match /{expected}/")
            }
            _ => continue,
        };
        return Ok(Some(failure));
    }
    if checks == 0 { Err(format!("{context} needs equals, not_equals, contains or matches")) } else { Ok(None) }
}

fn count_failure(count: i64, a: &Value) -> Result<Option<String>> {
    for (key, words) in [("count", "expected"), ("min", "expected at least"), ("max", "expected at most")] {
        if a.get(key).is_none() {
            continue;
        }
        let wanted = whole(a, key, 0)?;
        let fails = match key {
            "count" => count != wanted,
            "min" => count < wanted,
            _ => count > wanted,
        };
        if fails {
            return Ok(Some(format!("{words} {wanted}")));
        }
    }
    Ok(None)
}

/// The first one, top left first, whose centre is on screen if one's is.
fn first_of(all: &[Value], selector: &Value, keys: &[&str]) -> Option<Value> {
    let found = nodes::sorted(nodes::all(all, selector), keys);
    nodes::on_screen_first(found, all).first().map(|n| (*n).clone())
}

impl Sim {
    // MARK: - Touches

    fn linger(&self, post_delay: f64) -> Result<()> {
        proc::sleep(post_delay.max(self.tap_settle))
    }

    pub(super) fn tap_point(&mut self, x: f64, y: f64, post_delay: f64) -> Result<()> {
        self.touch();
        let delay = post_delay.max(self.tap_settle);
        let capped = delay.min(MAX_POST_DELAY);
        self.axe(&["tap", "-x", &format!("{x:.2}"), "-y", &format!("{y:.2}"), "--post-delay", &capped.to_string()])?;
        if delay > capped { proc::sleep(delay - capped) } else { Ok(()) }
    }

    fn tap_node(&mut self, node: &Value, post_delay: f64) -> Result<()> {
        let (x, y) = nodes::center(node)?;
        self.tap_point(x, y, post_delay)
    }

    /// Holds one finger: a context menu.
    fn hold(&mut self, (x, y): Point, seconds: f64, post_delay: f64) -> Result<()> {
        self.touch();
        let (x, y) = (format!("{x:.2}"), format!("{y:.2}"));
        self.axe(&["touch", "-x", &x, "-y", &y, "--down", "--up", "--delay", &seconds.to_string()])?;
        self.linger(post_delay)
    }

    /// Both taps in one AXe session: two of them land too far apart.
    fn double_tap(&mut self, (x, y): Point, post_delay: f64) -> Result<()> {
        self.touch();
        let tap = format!("tap -x {x:.2} -y {y:.2}");
        self.batch(&[&tap, "sleep 0.08", &tap])?;
        self.linger(post_delay)
    }

    /// Moves one finger, after resting `hold` seconds on the start, as a drag and drop needs.
    fn drag(&mut self, from: Point, to: Point, hold: f64, duration: f64, post_delay: f64) -> Result<()> {
        self.touch();
        let [fx, fy, tx, ty] = [from.0, from.1, to.0, to.1].map(|n| format!("{n:.2}"));
        let seconds = duration.to_string();
        if hold <= 0.0 {
            let args =
                ["drag", "--start-x", &fx, "--start-y", &fy, "--end-x", &tx, "--end-y", &ty, "--duration", &seconds];
            self.axe(&args)?;
        } else {
            let down = format!("touch -x {fx} -y {fy} --down");
            let rest = format!("sleep {hold}");
            let swipe = format!("swipe --start-x {fx} --start-y {fy} --end-x {tx} --end-y {ty} --duration {seconds}");
            let up = format!("touch -x {tx} -y {ty} --up");
            self.axe(&["batch", "--step", &down, "--step", &rest, "--step", &swipe, "--step", &up])?;
        }
        self.linger(post_delay)
    }

    fn swipe(&mut self, (from, to): (Point, Point), duration: f64, post_delay: f64) -> Result<()> {
        self.touch();
        let [fx, fy, tx, ty, seconds, delay] =
            [from.0, from.1, to.0, to.1, duration, post_delay].map(|n| n.to_string());
        let args =
            ["swipe", "--start-x", &fx, "--start-y", &fy, "--end-x", &tx, "--end-y", &ty, "--duration", &seconds];
        self.axe(&[&args[..], &["--post-delay", &delay]].concat()).map(|_| ())
    }

    fn press_at(&mut self, kind: &str, a: &Value, at: Point, post_delay: f64) -> Result<()> {
        match kind {
            "long_press" => self.hold(at, number(a, "duration", 1.0)?, post_delay),
            "double_tap" => self.double_tap(at, post_delay),
            _ => self.tap_point(at.0, at.1, post_delay),
        }
    }

    // MARK: - Keys

    /// Steps of one AXe session, between two sleeps.
    fn batch(&mut self, steps: &[&str]) -> Result<()> {
        let mut args = vec!["batch", "--step", KEY_SLEEP];
        args.extend(steps.iter().flat_map(|s| ["--step", s]));
        args.extend(["--step", KEY_SLEEP]);
        self.axe(&args).map(|_| ())
    }

    fn press_keys(&mut self, code: u32, count: i64) -> Result<()> {
        self.invalidate();
        let key = format!("key {code}");
        self.batch(&[key.as_str(), "sleep 0.05"].repeat(count.max(1) as usize))
    }

    /// Selects all, then deletes: wherever the cursor is.
    fn clear_focused(&mut self) -> Result<()> {
        self.invalidate();
        self.batch(&["key-combo --modifiers 227 --key 4", "sleep 0.2", "key 42"])
    }

    /// Command-A is now and then eaten by the edit menu: what the field still shows is deleted from its end. An empty
    /// field shows its placeholder, where deleting does nothing.
    fn verify_cleared(&mut self, selector: &Value, timeout: f64, prompts: &[Value]) -> Result<()> {
        proc::sleep(0.2)?;
        // One found by its old text no longer has it.
        let selector = nodes::without(selector, "value");
        let field = self.resolve_node(&selector, timeout, prompts, &|n| nodes::text_field(n, &selector))?;
        let left = nodes::text(&field, "AXValue").chars().count();
        if left == 0 {
            return Ok(());
        }
        self.invalidate();
        let mut steps = vec!["key-combo --modifiers 227 --key 81", "sleep 0.1"];
        steps.extend(["key 42", "sleep 0.03"].repeat(left + 2));
        self.batch(&steps)
    }

    /// A gesture's point: `[x, y]`, one with x and y, or a selector.
    fn point(&mut self, v: &Value, timeout: f64, prompts: &[Value], context: &str) -> Result<Point> {
        if let Some(point) = pair(v) {
            return point;
        }
        if v.get("x").is_some() && v.get("y").is_some() {
            return Ok((number(v, "x", 0.0)?, number(v, "y", 0.0)?));
        }
        if nodes::has_selector(v) {
            return nodes::center(&self.resolve_node(&nodes::selector_of(v, None), timeout, prompts, &|_| true)?);
        }
        Err(format!("{context} needs x/y, an [x, y] point or a selector (label, id, …)"))
    }

    // MARK: - Steps

    /// Runs one step: what it has to tell. `settles`: the flow's gestures wait for the screen to come to rest.
    pub(crate) fn execute(
        &mut self,
        a: &Value,
        artifacts: &Path,
        index: usize,
        prompts: &[Value],
        settles: bool,
        bundle: &str,
    ) -> Result<Option<Value>> {
        let kind = required_text(a, "type", &at(index))?;
        if let Some(trail) = &mut self.trail {
            trail.start_action();
        }
        let mut result = self.act(a, artifacts, index, prompts, bundle)?;
        // An optional tap that found nothing changed no screen.
        let missing = result.as_ref().is_some_and(|r| r["optional_missing"] == true);
        let gesture = GESTURES.contains(&kind.as_str());
        if let Some(trail) = self.trail.as_mut().filter(|_| !missing && (gesture || MOVES.contains(&kind.as_str()))) {
            trail.gesture(a);
        }
        let expected = a.get("expect").filter(|e| !e.is_null());
        if let Some(expected) = expected {
            if !expected.is_object() {
                return Err(format!("step {index}: expect must be a selector object"));
            }
            if proc::truthy(expected) && !missing {
                self.wait_selector(expected, number(a, "expect_timeout", 2.0)?, prompts, 0.0)
                    .map_err(|e| format!("step {index}: expected {expected} after {kind}; {e}"))?;
            }
        }
        let settle = a.get("settle").cloned().unwrap_or(json!(settles));
        if gesture && proc::truthy(&settle) {
            let timeout = if settle.is_boolean() { SETTLE } else { proc::float(&settle)? };
            let settled = self.wait_settled(timeout);
            result.get_or_insert_with(|| json!({}))["settled"] = json!(settled);
        }
        Ok(result)
    }

    fn act(
        &mut self,
        a: &Value,
        artifacts: &Path,
        index: usize,
        prompts: &[Value],
        bundle: &str,
    ) -> Result<Option<Value>> {
        let kind = required_text(a, "type", &at(index))?;
        let kind = match kind.as_str() {
            "rotate_gesture" => "rotate",
            "set_orientation" => "orientation",
            other => other,
        };
        let timeout = number(a, "timeout", 6.0)?;
        let post_delay = number(a, "post_delay", 0.15)?;
        let needed = |key: &str| required(a, key, &at(index));
        let needed_text = |key: &str| required_text(a, key, &at(index));
        let app = a["app"].as_str().filter(|s| !s.is_empty()).unwrap_or(bundle);
        let udid = self.udid.clone();
        if let Some((_, why)) = IPHONE_ONLY.iter().find(|(k, _)| *k == kind) {
            return Err(format!(
                "{kind} works on an iPhone only, not on the Simulator: {why}; run it with anytap runner"
            ));
        }
        match kind {
            "wait" => {
                self.wait_selector(a, timeout, prompts, 0.0)?;
            }
            "wait_absent" => self.wait_absent(a, timeout, prompts)?,
            "assert_absent" => self.assert_absent(a, number(a, "seconds", 3.0)?, prompts)?,
            "pause" => proc::sleep(number(a, "seconds", 1.0)?)?,
            "duo" => {
                let pose = needed_text("pose")?;
                let orientation = duo::orientation(&pose, a["orientation"].as_str(), &format!("action {index}: duo"))?;
                let display = self.set_pose(&pose, Some(&orientation))?;
                return Ok(Some(json!({"pose": pose, "orientation": orientation, "display": display})));
            }
            "long_press" | "double_tap" if a.get("x").is_some() && a.get("y").is_some() => {
                self.press_at(kind, a, (number(a, "x", 0.0)?, number(a, "y", 0.0)?), post_delay)?;
            }
            "tap_label" | "long_press" | "double_tap" => {
                return self.tap_label(kind, a, index, timeout, post_delay, prompts);
            }
            "tap_point" => {
                let (x, y) = (proc::float(needed("x")?)?, proc::float(needed("y")?)?);
                self.tap_point(x, y, post_delay)?;
            }
            "tap_first" => {
                let all = self.wait_selector(a, timeout, prompts, REUSE)?;
                let keys: Vec<&str> =
                    a["sort"].as_array().map_or(vec!["y", "x"], |l| l.iter().filter_map(Value::as_str).collect());
                let first = first_of(&all, a, &keys).ok_or(format!("no node matched tap_first at action {index}"))?;
                self.tap_node(&first, post_delay)?;
            }
            "tap_nearest" => self.tap_nearest(a, index, timeout, post_delay, prompts)?,
            "swipe" => {
                let duration = number(a, "duration", 0.3)?;
                if nodes::has_selector(a) {
                    let node = self.resolve_node(&nodes::selector_of(a, None), timeout, prompts, &|_| true)?;
                    let (from, to) = swipe_points(a, nodes::frame(&node).unwrap_or_default(), index)?;
                    // A row's swipe actions ignore AXe's swipe (Xcode 27.0); a drag shows them.
                    self.drag(from, to, 0.0, duration, post_delay.max(0.4))?;
                } else {
                    let screen = if a.get("direction").is_some() {
                        nodes::screen_frame(&*self.hierarchy(0.0)?)
                    } else {
                        Frame::default()
                    };
                    self.swipe(swipe_points(a, screen, index)?, duration, post_delay)?;
                }
            }
            "scroll_to" => self.scroll_to(a, index, timeout, prompts)?,
            "drag" => {
                let from = self.point(needed("from")?, timeout, prompts, &format!("action {index}: drag 'from'"))?;
                let to = self.point(needed("to")?, timeout, prompts, &format!("action {index}: drag 'to'"))?;
                self.drag(from, to, number(a, "hold", 0.6)?, number(a, "duration", 0.8)?, post_delay)?;
            }
            "edge_swipe" | "back" => {
                let edge =
                    if kind == "back" { "left".into() } else { a.get("edge").map_or("left".into(), proc::plain) };
                let screen = nodes::screen_frame(&*self.hierarchy(REUSE)?);
                let (from, to) = edge_points(&edge, number(a, "at", 0.5)?, number(a, "distance", 0.8)?, &screen)?;
                // On iOS 26.5 a plain swipe or drag misses the system's edge gestures; a finger put down first, then
                // moved, gets them. The screen a back swipe leads to still slides in.
                let delay = if kind == "back" { post_delay.max(0.6) } else { post_delay };
                self.drag(from, to, 0.05, number(a, "duration", 0.3)?, delay)?;
            }
            "pull_to_refresh" => {
                let area = if nodes::has_selector(a) {
                    let node = self.resolve_node(&nodes::selector_of(a, None), timeout, prompts, &|_| true)?;
                    nodes::frame(&node).unwrap_or_default()
                } else {
                    nodes::screen_frame(&*self.hierarchy(0.0)?)
                };
                let x = area.x + area.w / 2.0;
                let (from, to) = ((x, area.y + area.h * 0.25), (x, area.y + area.h * 0.75));
                self.drag(from, to, 0.0, number(a, "duration", 0.8)?, post_delay.max(1.0))?;
            }
            "dump" => return self.dump(a, artifacts, index, timeout, prompts),
            "screenshot" => {
                self.clear_prompts(prompts)?;
                let path = artifacts.join(a.get("name").map_or(format!("step-{index:02}.png"), proc::plain));
                let display = a["display"].as_str();
                let mut result = json!({"path": path});
                if a.get("stable") == Some(&json!(false)) {
                    self.screenshot(&path, display)?;
                } else {
                    let (wait, ratio) = (number(a, "stable_timeout", 3.0)?, number(a, "stable_ratio", 0.005)?);
                    result["stable"] = json!(self.stable_screenshot(&path, wait, ratio, display)?);
                }
                if let Some(display) = display {
                    result["display"] = json!(display);
                }
                return Ok(Some(result));
            }
            "motion" => return self.motion(a, artifacts),
            "type_text" => {
                let text = needed_text("text")?;
                let selector = nodes::selector_of(a, None);
                if nodes::has_selector(a) {
                    // The keyboard needs a moment to come up.
                    let node = self.resolve_node(&selector, timeout, prompts, &|_| true)?;
                    self.tap_node(&node, post_delay.max(0.5))?;
                }
                if flag(a, "clear") {
                    self.clear_focused()?;
                    if nodes::has_selector(a) {
                        self.verify_cleared(&selector, timeout, prompts)?;
                    }
                }
                self.invalidate();
                self.batch(&[&format!("type {}", shell_word(&text))])?;
            }
            "clear_text" => {
                let selector = nodes::selector_of(a, None);
                let is_field = |n: &&Value| nodes::text_field(n, &selector);
                let all = self.wait_nodes(&mut |all| all.iter().any(|n| is_field(&n)), timeout, prompts, REUSE)?;
                let field = nodes::sorted(all.iter().filter(is_field), &["y", "x"])
                    .first()
                    .map(|n| (*n).clone())
                    .unwrap_or_default();
                let y = nodes::center(&field)?.1;
                // Near its end, away from a caption that shares its frame.
                let x = nodes::edge(&field, "x", 0.0) + nodes::edge(&field, "width", 0.0) * 0.85;
                self.tap_point(x, y, post_delay.max(0.5))?;
                self.clear_focused()?;
                if proc::truthy(&selector) {
                    self.verify_cleared(&selector, timeout, prompts)?;
                }
                // An empty field shows its placeholder: say what it shows.
                let after = self.hierarchy(0.0)?;
                let off = |n: &Value| nodes::center(n).map_or(f64::MAX, |c| (c.1 - y).abs());
                let nearest = after.iter().filter(is_field).min_by(|a, b| off(a).total_cmp(&off(b)));
                return Ok(Some(json!({"value": nearest.map(|n| nodes::text(n, "AXValue")).unwrap_or_default()})));
            }
            "press_key" => {
                self.press_keys(key_code(needed("key")?)?, whole(a, "count", 1)?)?;
                proc::sleep(post_delay)?;
            }
            "key_combo" => {
                let names: Vec<&str> =
                    a["modifiers"].as_array().into_iter().flatten().map(|m| m.as_str().unwrap_or_default()).collect();
                let code = |name: &&str| MODIFIERS.iter().find(|(n, _)| n == name).map(|(_, c)| c.to_string());
                let codes: Option<Vec<String>> = names.iter().map(code).collect();
                let codes = codes.filter(|c| !c.is_empty()).ok_or_else(|| {
                    format!("action {index}: modifiers must be a list of {}", MODIFIERS.map(|(n, _)| n).join(", "))
                })?;
                self.axe(&[
                    "key-combo",
                    "--modifiers",
                    &codes.join(","),
                    "--key",
                    &key_code(needed("key")?)?.to_string(),
                ])?;
                self.invalidate();
            }
            "dismiss_keyboard" => {
                if let Some(button) = a.get("button") {
                    let node = self.resolve_node(&json!({"label": button}), timeout, prompts, &|_| true)?;
                    self.tap_node(&node, post_delay)?;
                } else {
                    // The first Return can be spent on a suggestion.
                    for _ in 0..DISMISS_ATTEMPTS {
                        self.press_keys(40, 1)?;
                        proc::sleep(post_delay.max(0.4))?;
                        if !self.hierarchy(0.0)?.iter().any(nodes::is_keyboard_key) {
                            break;
                        }
                    }
                }
            }
            "set_switch" => return self.set_switch(a, index, timeout, post_delay, prompts),
            "set_slider" => return self.set_slider(a, index, timeout, post_delay, prompts),
            "set_picker" => return self.set_picker(a, index, timeout, prompts),
            "tap_alert" => return self.tap_alert(a, index, timeout, post_delay, prompts),
            "assert_value" => {
                let selector = nodes::selector_of(a, None);
                let attribute = a.get("attribute").map_or("value".into(), proc::plain);
                let key = match attribute.as_str() {
                    "value" => "AXValue",
                    "label" => "AXLabel",
                    _ => return Err(format!("action {index}: attribute must be value or label")),
                };
                check_text("", a, &format!("action {index}: assert_value"))?;
                let mut complaint = |all: &[Value]| {
                    let found = nodes::sorted(
                        all.iter().filter(|n| nodes::matches(n, &selector) && nodes::tappable(n)),
                        &["y", "x"],
                    );
                    let Some(first) = found.first() else { return Some("no node matched the selector".into()) };
                    let failure = check_text(&nodes::text(first, key), a, "assert_value").unwrap_or_else(Some)?;
                    Some(format!("{attribute} {failure}"))
                };
                self.poll_until(&mut complaint, timeout, prompts)?;
            }
            "assert_count" => {
                let selector = nodes::selector_of(a, None);
                if !["count", "min", "max"].iter().any(|k| a.get(*k).is_some()) {
                    return Err(format!("action {index}: assert_count needs count, min or max"));
                }
                count_failure(0, a)?;
                let mut seen = 0;
                let mut complaint = |all: &[Value]| {
                    let found = all.iter().filter(|n| nodes::matches(n, &selector) && nodes::tappable(n)).collect();
                    seen = nodes::deduped(found).len();
                    let failure = count_failure(seen as i64, a).unwrap_or_else(Some)?;
                    Some(format!("{seen} nodes matched, {failure}"))
                };
                self.poll_until(&mut complaint, timeout, prompts)?;
                return Ok(Some(json!({"count": seen})));
            }
            "press_button" => {
                let button = needed_text("button")?;
                let Some((_, name)) = BUTTONS.iter().find(|(n, _)| *n == button) else {
                    let more =
                        if button.starts_with("volume") { "; volume buttons need a physical iPhone" } else { "" };
                    return Err(format!(
                        "action {index}: Simulator buttons are {}{more}",
                        BUTTONS.map(|(n, _)| n).join(", ")
                    ));
                };
                self.invalidate();
                // Siri answers only a held press.
                let hold = number(a, "duration", if button == "siri" { 1.5 } else { BUTTON_PRESS })?;
                self.axe(&["button", name, "--duration", &hold.to_string()])?;
                proc::sleep(post_delay.max(1.0))?;
            }
            "launch" | "activate" | "terminate" => {
                if app.is_empty() {
                    return Err(format!("action {index}: {kind} needs 'app'"));
                }
                match kind {
                    "terminate" => {
                        proc::run(&["xcrun", "simctl", "terminate", &udid, app])?;
                    }
                    // `simctl launch` brings a running app to the front without restarting it.
                    "activate" => self.launch(app, &[], false)?,
                    _ => {
                        let arguments =
                            a["launch_arguments"].as_array().into_iter().flatten().map(proc::plain).collect::<Vec<_>>();
                        self.launch(app, &arguments, false)?;
                    }
                }
                self.invalidate();
            }
            "open_url" => {
                proc::command(&["xcrun", "simctl", "openurl", &udid, &needed_text("url")?])?;
                self.invalidate();
            }
            "shake" => {
                // UIKit on the Simulator listens for this; Hardware › Shake posts it too.
                proc::command(&[
                    "xcrun",
                    "simctl",
                    "spawn",
                    &udid,
                    "notifyutil",
                    "-p",
                    "com.apple.UIKit.SimulatorShake",
                ])?;
                self.invalidate();
            }
            "set_appearance" => {
                let mode = needed_text("appearance")?;
                if !self.previous_ui.iter().any(|(key, _)| key == "appearance") {
                    let current = proc::run(&["xcrun", "simctl", "ui", &udid, "appearance"])?.out.trim().to_owned();
                    if APPEARANCES.contains(&current.as_str()) && current != mode {
                        self.previous_ui.push(("appearance".into(), current));
                        self.journal_settings();
                    }
                }
                proc::command(&["xcrun", "simctl", "ui", &udid, "appearance", &mode])?;
                self.invalidate();
            }
            "set_permission" => {
                let verb = a["action"].as_str().unwrap_or_default();
                if !["grant", "revoke", "reset"].contains(&verb) {
                    return Err(format!("action {index}: set_permission needs action: grant, revoke or reset"));
                }
                let service = needed_text("service")?;
                if let Some(lease) = self.lease.as_ref().filter(|_| !app.is_empty() && verb != "reset") {
                    // A grant can outlive the app.
                    let own = json!([service, app]);
                    let mut all = lease.journal.get("privacy").and_then(Value::as_array).cloned().unwrap_or_default();
                    all.retain(|e| *e != own);
                    all.push(own);
                    self.journal("privacy", json!(all));
                }
                let mut args = vec!["xcrun", "simctl", "privacy", &udid, verb, &service];
                if !app.is_empty() {
                    args.push(app);
                }
                proc::command(&args)?;
                self.invalidate();
            }
            "set_location" => {
                if flag(a, "clear") {
                    proc::command(&["xcrun", "simctl", "location", &udid, "clear"])?;
                } else {
                    self.journal("location", json!(true));
                    let place = format!("{},{}", proc::float(needed("latitude")?)?, proc::float(needed("longitude")?)?);
                    proc::command(&["xcrun", "simctl", "location", &udid, "set", &place])?;
                }
            }
            "push_notification" => {
                if app.is_empty() {
                    return Err(format!("action {index}: push_notification needs 'app'"));
                }
                let word = |key: &str, default: &str| a.get(key).cloned().unwrap_or(json!(default));
                let alert = json!({"aps": {"alert": {"title": word("title", "Test"), "body": word("body", "")}}});
                let payload = a.get("payload").filter(|p| proc::truthy(p)).unwrap_or(&alert).to_string();
                let args = proc::words(&["xcrun", "simctl", "push", &udid, app, "-"]);
                proc::checked(&args, proc::Options { input: Some(&payload), ..Default::default() }).map_err(|e| {
                    if !e.contains("not authorized") {
                        return e;
                    }
                    format!(
                        "{e} — the app has not been granted notification permission yet: let it ask \
                         (and add \"Allow\" to setup.optional_permission_labels) before pushing"
                    )
                })?;
                self.invalidate();
            }
            "status_bar" => {
                if flag(a, "clear") {
                    proc::command(&["xcrun", "simctl", "status_bar", &udid, "clear"])?;
                } else {
                    let set = |(key, name): &(&str, &str)| Some([(*name).to_owned(), proc::plain(a.get(*key)?)]);
                    let flags: Vec<String> = STATUS_BAR.iter().filter_map(set).flatten().collect();
                    if flags.is_empty() {
                        return Err(format!(
                            "action {index}: status_bar needs clear or one of {}",
                            STATUS_BAR.map(|(k, _)| k).join(", ")
                        ));
                    }
                    self.journal("status_bar", json!(true));
                    let args = [proc::words(&["xcrun", "simctl", "status_bar", &udid, "override"]), flags].concat();
                    proc::checked(&args, Default::default())?;
                }
            }
            "set_clipboard" => {
                let text = needed_text("text")?;
                let args = proc::words(&["xcrun", "simctl", "pbcopy", &udid]);
                proc::checked(&args, proc::Options { input: Some(&text), ..Default::default() })?;
                // On iOS 27 (Xcode 27.0) it exits 0 and the pasteboard stays empty.
                let deadline = Instant::now() + proc::span(timeout.min(3.0));
                while proc::command(&["xcrun", "simctl", "pbpaste", &udid])?.out != text {
                    if Instant::now() >= deadline {
                        return Err(
                            "simctl pbcopy did not reach the simulator's pasteboard (seen on Xcode 27.0 / iOS 27); \
                                    set_clipboard works on Xcode 26 simulators and on a physical iPhone"
                                .into(),
                        );
                    }
                    proc::sleep(0.3)?;
                }
            }
            "assert_clipboard" => {
                // It follows a copy a moment later.
                let deadline = Instant::now() + proc::span(timeout);
                loop {
                    let actual = proc::command(&["xcrun", "simctl", "pbpaste", &udid])?.out;
                    let Some(failure) = check_text(&actual, a, &format!("action {index}: assert_clipboard"))? else {
                        break;
                    };
                    if Instant::now() >= deadline {
                        return Err(format!("clipboard {failure} after {}s", proc::short(timeout)));
                    }
                    proc::sleep(0.3)?;
                }
            }
            _ => return Err(format!("unsupported action type '{kind}'")),
        }
        Ok(None)
    }

    pub(super) fn journal_settings(&mut self) {
        let all: serde_json::Map<String, Value> = self.previous_ui.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        self.journal("ui", Value::Object(all));
    }

    /// One read finds the control, past any prompt in the way; then its frame is tapped.
    fn tap_label(
        &mut self,
        kind: &str,
        a: &Value,
        index: usize,
        timeout: f64,
        post_delay: f64,
        prompts: &[Value],
    ) -> Result<Option<Value>> {
        if !["label", "label_contains", "id"].iter().any(|k| a.get(*k).is_some()) {
            return Err(match kind {
                "tap_label" => format!("missing 'label' or 'id' in action {index}"),
                _ => format!("{kind} needs 'label', 'id' or x and y in action {index}"),
            });
        }
        let selector = nodes::selector_of(a, Some("Button"));
        let explicit = a.get("element_type").is_some();
        let all = if flag(a, "optional") {
            self.hierarchy(0.0)?
        } else {
            let mut found = |all: &[Value]| nodes::tap_target(all, &selector, explicit).is_some();
            self.wait_found(&selector, &mut found, timeout, prompts, REUSE)?
        };
        let Some(target) = nodes::tap_target(&all, &selector, explicit) else {
            return Ok(Some(json!({"optional_missing": true})));
        };
        self.press_at(kind, a, nodes::center(target)?, post_delay)?;
        let tapped = nodes::kind(target);
        Ok((selector["element_type"] != tapped).then(|| json!({"fallback_type": tapped})))
    }

    /// Taps the one of `target` nearest to `anchor`.
    fn tap_nearest(&mut self, a: &Value, index: usize, timeout: f64, post_delay: f64, prompts: &[Value]) -> Result<()> {
        let (target, anchor) = (required(a, "target", &at(index))?, required(a, "anchor", &at(index))?);
        let axis = a["axis"].as_str().unwrap_or("y");
        let any = |all: &[Value], s: &Value| all.iter().any(|n| nodes::matches(n, s));
        let tap = |sim: &mut Sim| -> Result<()> {
            let all = sim.wait_nodes(&mut |all| any(all, target) && any(all, anchor), timeout, prompts, REUSE)?;
            let (targets, anchors) = (nodes::all(&all, target), nodes::all(&all, anchor));
            if anchors.len() != 1 || targets.is_empty() {
                return Err(format!(
                    "tap_nearest requires one anchor and at least one target; got {}/{}",
                    anchors.len(),
                    targets.len()
                ));
            }
            let place = |n: &Value| n["frame"].get(axis).map_or(Err(format!("no '{axis}' in a frame")), proc::float);
            let from = place(anchors[0])?;
            let mut nearest: Option<(f64, &Value)> = None;
            for n in targets {
                let off = (place(n)? - from).abs();
                if nearest.is_none_or(|(d, _)| off < d) {
                    nearest = Some((off, n));
                }
            }
            sim.tap_node(nearest.expect("a target").1, post_delay)
        };
        tap(self)?;
        let Some(success) = a.get("success").filter(|s| proc::truthy(s)) else { return Ok(()) };
        let dismiss: Vec<&Value> = match a.get("dismiss") {
            Some(Value::Array(l)) => l.iter().collect(),
            Some(one @ Value::Object(_)) => vec![one],
            _ => Vec::new(),
        };
        let mut done = |all: &[Value]| any(all, success) || dismiss.iter().any(|s| any(all, s));
        let all = self.wait_nodes(&mut done, timeout, prompts, 0.0)?;
        if any(&all, success) {
            return Ok(());
        }
        // What came up instead is put away, and the tap made again.
        let found = nodes::sorted(dismiss.iter().flat_map(|s| nodes::all(&all, s)), &["y", "x"]);
        let first = found.first().ok_or("tap_nearest reached neither success nor dismiss selector")?;
        self.tap_node(first, post_delay)?;
        tap(self)?;
        self.wait_selector(success, timeout, prompts, 0.0).map(|_| ())
    }

    fn scroll_to(&mut self, a: &Value, index: usize, timeout: f64, prompts: &[Value]) -> Result<()> {
        let limit = whole(a, "max_swipes", 6)?;
        let (mut previous, mut still) = (String::new(), 0);
        for attempt in 0..=limit {
            let all = self.wait_any(timeout, prompts, 0.0)?;
            if all.iter().any(|n| nodes::matches(n, a)) {
                return Ok(());
            }
            if let Some(alert) = nodes::system_alert(&all) {
                return Err(format!(
                    "a system alert covers the app: '{}'; add its button to setup.optional_permission_labels or a tap_alert step before this one",
                    nodes::text(alert, "AXLabel")
                ));
            }
            // Two swipes that moved nothing: the list's end.
            let signature = nodes::signature(&all);
            still = if signature == previous { still + 1 } else { 0 };
            previous = signature;
            if attempt == limit || still >= 2 {
                let labels = nodes::visible_labels(&all, 25).join(", ");
                let target = [&a["label"], &a["label_contains"]].into_iter().find(|v| proc::truthy(v));
                let target = target.map_or("selector".into(), proc::plain);
                let end = if still >= 2 { "; the screen stopped moving (end of the list)" } else { "" };
                return Err(format!("'{target}' not found after {attempt} swipes{end}; visible labels: [{labels}]"));
            }
            let way = json!({"direction": a.get("direction").cloned().unwrap_or(json!("up"))});
            self.swipe(swipe_points(&way, nodes::screen_frame(&all), index)?, 0.3, 0.4)?;
        }
        Ok(())
    }

    fn dump(
        &mut self,
        a: &Value,
        artifacts: &Path,
        index: usize,
        timeout: f64,
        prompts: &[Value],
    ) -> Result<Option<Value>> {
        let settle = a.get("settle_seconds").filter(|s| proc::truthy(s)).map(proc::float).transpose()?;
        let settled = settle.map(|seconds| self.wait_settled(seconds));
        let all = self.wait_any(timeout, prompts, if settle.is_some() { REUSE } else { 0.0 })?;
        let name = a.get("name").map_or(format!("step-{index:02}"), proc::plain);
        let path = artifacts.join(format!("{name}-ui.json"));
        nodes::write_dump(&path, &all)?;
        let mut result = json!({"path": path, "labels": nodes::visible_labels(&all, 40)});
        if let Some(settled) = settled {
            result["settled"] = json!(settled);
        }
        Ok(Some(result))
    }

    /// Fails when the screen stands still.
    fn motion(&mut self, a: &Value, artifacts: &Path) -> Result<Option<Value>> {
        let frames = whole(a, "frames", 3)?;
        if frames < 2 {
            return Err("motion action needs at least two frames".into());
        }
        let region = a.get("region").cloned().unwrap_or(json!([0, 0, 1, 1]));
        let region: Vec<f64> = region.as_array().into_iter().flatten().map(proc::float).collect::<Result<_>>()?;
        let region: [f64; 4] = region.try_into().map_err(|_| "motion region must be [left, top, right, bottom]")?;
        let name = a.get("name").map_or("motion".into(), proc::plain);
        let paths: Vec<PathBuf> = (1..=frames).map(|i| artifacts.join(format!("{name}-{i}.png"))).collect();
        for (i, path) in paths.iter().enumerate() {
            if i > 0 {
                proc::sleep(number(a, "interval", 0.35)?)?;
            }
            self.screenshot(path, a["display"].as_str())?;
        }
        let pixel = whole(a, "pixel_threshold", 12)?.clamp(0, 255) as u8;
        let ratios: Vec<f64> =
            paths.windows(2).map(|p| motion_ratio(&p[0], &p[1], region, pixel)).collect::<Result<_>>()?;
        let least = ratios.iter().copied().fold(f64::MAX, f64::min);
        let threshold = number(a, "ratio_threshold", 0.001)?;
        if least < threshold {
            return Err(format!("motion {least:.6} is below {threshold:.6}"));
        }
        let ratios: Vec<f64> = ratios.into_iter().map(|r| proc::rounded(r, 6)).collect();
        let mut result = json!({"motion_ratio": proc::rounded(least, 6), "motion_ratios": ratios});
        if flag(a, "keep_frames") {
            result["frames"] = json!(paths);
        } else {
            paths.iter().for_each(|p| drop(std::fs::remove_file(p)));
        }
        Ok(Some(result))
    }

    fn set_switch(
        &mut self,
        a: &Value,
        index: usize,
        timeout: f64,
        post_delay: f64,
        prompts: &[Value],
    ) -> Result<Option<Value>> {
        let selector = nodes::selector_of(a, None);
        let on = proc::truthy(required(a, "on", &at(index))?);
        let wanted = if on { "1" } else { "0" };
        let node = self.resolve_node(&selector, timeout, prompts, &nodes::is_switch)?;
        if nodes::text(&node, "AXValue") == wanted {
            return Ok(Some(json!({"toggled": false})));
        }
        self.invalidate();
        let (x, y) = nodes::switch_point(&node)?;
        let (x, y) = (format!("{x:.2}"), format!("{y:.2}"));
        self.axe(&["touch", "-x", &x, "-y", &y, "--down", "--up", "--delay", SWITCH_PRESS])?;
        self.linger(post_delay)?;
        // The same switch is the one at the same place: its value is what changes.
        let mut moved = nodes::without(&selector, "value");
        let (x, y) = (nodes::edge(&node, "x", 0.0), nodes::edge(&node, "y", 0.0));
        moved["frame"] = json!({"min_x": x - 4.0, "max_x": x + 4.0, "min_y": y - 4.0, "max_y": y + 4.0});
        let mut complaint = |all: &[Value]| {
            let turned =
                |n: &Value| nodes::matches(n, &moved) && nodes::is_switch(n) && nodes::text(n, "AXValue") == wanted;
            (!all.iter().any(turned)).then(|| format!("switch did not turn {}", if on { "on" } else { "off" }))
        };
        self.poll_until(&mut complaint, timeout, prompts)?;
        Ok(Some(json!({"toggled": true})))
    }

    fn set_slider(
        &mut self,
        a: &Value,
        index: usize,
        timeout: f64,
        post_delay: f64,
        prompts: &[Value],
    ) -> Result<Option<Value>> {
        let mut selector = nodes::selector_of(a, None);
        let percent = match a.get("percent") {
            Some(p) => proc::float(p)?,
            None => {
                // `value` is where to set it, not what it shows.
                selector = nodes::without(&selector, "value");
                proc::float(required(a, "value", &at(index))?)? * 100.0
            }
        };
        if !(0.0..=100.0).contains(&percent) {
            return Err(format!("action {index}: percent must be 0-100"));
        }
        let tolerance = number(a, "tolerance", 2.0)?;
        let node = self.resolve_node(&selector, timeout, prompts, &nodes::is_slider)?;
        let id = nodes::text(&node, "AXUniqueId");
        let label = nodes::text(&node, "AXLabel");
        let target = if id.is_empty() { ["--label", &label] } else { ["--id", &id] };
        self.touch();
        // It fails when a stepped slider goes to the step beside; the thumb is dragged then.
        let args = ["slider", target[0], target[1], "--element-type", "Slider", "--value", &proc::short(percent)];
        let (_, said) = self.axe_any(&args)?;
        if said.out.contains("Multiple") || said.err.contains("Multiple") {
            // SwiftUI often nests a slider in a container of the same id.
            return Err(format!(
                "action {index}: AXe found several elements for this slider and cannot set one; \
                 move its thumb with `drag`, or run set_slider on an iPhone"
            ));
        }
        let mut current = None;
        for attempt in 0..=SLIDER_CORRECTIONS {
            let node = self.resolve_node(&selector, timeout, prompts, &nodes::is_slider)?;
            current = nodes::slider_percent(&node);
            let Some(now) = current.filter(|c| (c - percent).abs() > tolerance && attempt < SLIDER_CORRECTIONS) else {
                break;
            };
            let left = nodes::edge(&node, "x", 0.0) + THUMB_INSET;
            let travel = nodes::edge(&node, "width", 0.0) - 2.0 * THUMB_INSET;
            let y = nodes::center(&node)?.1;
            self.drag((left + travel * now / 100.0, y), (left + travel * percent / 100.0, y), 0.0, 0.5, 0.4)?;
        }
        if let Some(now) = current.filter(|c| (c - percent).abs() > tolerance) {
            let [now, percent, tolerance] = [now, percent, tolerance].map(proc::short);
            return Err(format!("slider is at {now}%, expected {percent}% (±{tolerance})"));
        }
        proc::sleep(post_delay)?;
        Ok(Some(json!({"percent": current})))
    }

    /// A wheel tells only where it is: the row's text (UIKit) or its number (SwiftUI). It is turned a row at a time;
    /// towards a number the way is known, a text is looked for ahead, then back.
    fn set_picker(&mut self, a: &Value, index: usize, timeout: f64, prompts: &[Value]) -> Result<Option<Value>> {
        let wanted = a
            .get("option")
            .or(a.get("index"))
            .ok_or(format!("action {index}: set_picker needs option (the row text) or index"))?;
        let row_number = a.get("index").map(|_| whole(a, "index", 0)).transpose()?;
        let selector = nodes::selector_of(a, None);
        let limit = whole(a, "max_steps", 15)?.max(0) as usize;
        let row = number(a, "row_height", 34.0)?;
        let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let turns = if row_number.is_some() { 2 * limit } else { 3 * limit };
        for step in 0..=turns {
            let takes =
                |n: &Value| nodes::is_picker(n) && (row_number.is_none() || all_digits(&nodes::text(n, "AXValue")));
            let node = self.resolve_node(&selector, timeout, prompts, &takes)?;
            let current = nodes::text(&node, "AXValue");
            let there = match row_number {
                Some(n) => current == n.to_string(),
                None => current.contains(&proc::plain(wanted)),
            };
            if there {
                return Ok(Some(json!({"steps": step})));
            }
            let up = match row_number {
                Some(n) => current.parse::<i64>().ok().map(|c| c < n),
                None => Some(step < limit),
            };
            let Some(up) = up.filter(|_| step < turns) else {
                return Err(format!("picker never showed '{}'; it shows '{current}'", proc::plain(wanted)));
            };
            let (x, y) = nodes::center(&node)?;
            self.drag((x, y), (x, if up { y - row } else { y + row }), 0.0, 0.4, 0.6)?;
        }
        Ok(None)
    }

    fn tap_alert(
        &mut self,
        a: &Value,
        index: usize,
        timeout: f64,
        post_delay: f64,
        prompts: &[Value],
    ) -> Result<Option<Value>> {
        let label = required_text(a, "button", &at(index))?;
        let system_only = flag(a, "system");
        let tapped = self.auto_tapped.clone();
        let before = tapped.borrow().len();
        // A declared prompt button may have been pressed by the wait itself.
        let by_itself = || {
            let tapped = tapped.borrow();
            let pressed = tapped[before..].iter().any(|t| t["button"] == label.as_str());
            pressed.then(|| json!({"alert": tapped.last().map(|t| &t["alert"]), "system": true, "auto_tapped": true}))
        };
        let mut ready =
            |all: &[Value]| by_itself().is_some() || nodes::alert_button(all, &label, system_only).is_some();
        let waited = self.wait_nodes(&mut ready, timeout, prompts, REUSE);
        if let Some(result) = by_itself() {
            return Ok(Some(result));
        }
        let all = match waited {
            Ok(all) => all,
            // A prompt iOS chose not to show.
            Err(_) if flag(a, "optional") => return Ok(Some(json!({"skipped": true}))),
            Err(e) => return Err(format!("no alert with a '{label}' button: {e}")),
        };
        let (button, sheet) = nodes::alert_button(&all, &label, system_only).ok_or("the alert went away")?;
        let system = nodes::system_alert(&all).is_some_and(|s| std::ptr::eq(s, sheet));
        self.tap_node(button, post_delay)?;
        self.invalidate();
        if system {
            self.forget_alert(sheet);
        }
        Ok(Some(json!({"alert": nodes::text(sheet, "AXLabel"), "system": system})))
    }
}

#[cfg(test)]
mod tests {
    use super::super::nodes::tests::node;
    use super::*;

    /// A Simulator whose reads are these trees in turn; the last one stays.
    fn sim(trees: &[&[Value]]) -> Sim {
        let mut trees: Vec<Value> = trees.iter().map(|t| json!(t)).collect();
        proc::tests::fake(move |args| {
            let reads = args.get(1).is_some_and(|a| a == "describe-ui");
            let out = match reads {
                true if trees.len() > 1 => trees.remove(0).to_string(),
                true => trees[0].to_string(),
                false => String::new(),
            };
            Ok(proc::Output { out, ..Default::default() })
        });
        Sim::new("SIM")
    }

    fn go(sim: &mut Sim, a: Value) -> Result<Option<Value>> {
        sim.execute(&a, Path::new("/tmp"), 1, &[], false, "com.x")
    }

    /// What AXe was told, but reads.
    fn told() -> Vec<String> {
        let all = proc::tests::calls().into_iter().filter(|c| c[0] != "xcrun" && c[1] != "describe-ui");
        all.map(|c| c[1..c.len() - 2].join(" ")).collect()
    }

    fn taps() -> Vec<String> {
        told()
            .into_iter()
            .filter(|t| t.starts_with("tap "))
            .map(|t| t.split(" --post").next().unwrap().to_owned())
            .collect()
    }

    fn app() -> Value {
        node("Application", "App", [0, 0, 400, 800])
    }

    #[test]
    fn a_label_is_tapped_where_it_is() {
        let mut s = sim(&[&[node("Button", "Yes", [10, 20, 100, 40])]]);
        assert_eq!(go(&mut s, json!({"type": "tap_label", "label": "Yes"})), Ok(None));
        assert_eq!(told(), ["tap -x 60.00 -y 40.00 --post-delay 0.15"]);
        let mut s = sim(&[&[node("StaticText", "Yes", [10, 20, 100, 40])]]);
        assert_eq!(
            go(&mut s, json!({"type": "tap_label", "label": "Yes"})),
            Ok(Some(json!({"fallback_type": "StaticText"})))
        );
        let missing = json!({"type": "tap_label", "label": "No", "optional": true, "expect": {"label": "Next"}, "expect_timeout": 0.01});
        assert_eq!(go(&mut s, missing), Ok(Some(json!({"optional_missing": true}))));
        assert!(go(&mut s, json!({"type": "tap_label"})).unwrap_err().contains("missing 'label' or 'id'"));
        let typed = json!({"type": "tap_label", "label": "Yes", "element_type": "Button", "timeout": 0.01});
        assert!(go(&mut s, typed).unwrap_err().contains("exists as StaticText, not Button"));
    }

    #[test]
    fn an_expected_screen_is_waited_for() {
        let (first, next) = (node("Button", "Go", [0, 0, 10, 10]), node("Button", "Done", [0, 0, 10, 10]));
        let mut s = sim(&[&[first], &[next]]);
        go(&mut s, json!({"type": "tap_label", "label": "Go", "expect": {"label": "Done"}})).unwrap();
        let failed =
            go(&mut s, json!({"type": "tap_point", "x": 1, "y": 1, "expect": {"label": "No"}, "expect_timeout": 0.01}))
                .unwrap_err();
        assert!(failed.starts_with("step 1: expected {\"label\":\"No\"} after tap_point; timed out"), "{failed}");
        assert!(failed.contains("visible labels: [Done (Button)]"));
        assert!(
            go(&mut s, json!({"type": "pause", "expect": "Done"}))
                .unwrap_err()
                .contains("expect must be a selector object")
        );
    }

    #[test]
    fn gestures_are_one_axe_session_each() {
        let mut s = sim(&[&[app(), node("Button", "Hold", [0, 100, 100, 40])]]);
        go(&mut s, json!({"type": "long_press", "label": "Hold", "duration": 1.5})).unwrap();
        go(&mut s, json!({"type": "double_tap", "x": 10, "y": 20})).unwrap();
        go(&mut s, json!({"type": "drag", "from": {"label": "Hold"}, "to": [300, 500], "hold": 0.7})).unwrap();
        go(&mut s, json!({"type": "back"})).unwrap();
        go(&mut s, json!({"type": "swipe", "label": "Hold", "direction": "left"})).unwrap();
        go(&mut s, json!({"type": "swipe", "direction": "up"})).unwrap();
        go(&mut s, json!({"type": "press_key", "key": "Delete", "count": 0})).unwrap();
        go(&mut s, json!({"type": "key_combo", "modifiers": ["command", "shift"], "key": "a"})).unwrap();
        go(&mut s, json!({"type": "press_button", "button": "siri"})).unwrap();
        go(&mut s, json!({"type": "type_text", "text": "it's"})).unwrap();
        assert_eq!(
            told(),
            [
                "touch -x 50.00 -y 120.00 --down --up --delay 1.5",
                "batch --step sleep 0.3 --step tap -x 10.00 -y 20.00 --step sleep 0.08 --step tap -x 10.00 -y 20.00 --step sleep 0.3",
                "batch --step touch -x 50.00 -y 120.00 --down --step sleep 0.7 --step swipe --start-x 50.00 --start-y 120.00 \
                 --end-x 300.00 --end-y 500.00 --duration 0.8 --step touch -x 300.00 -y 500.00 --up",
                "batch --step touch -x 1.00 -y 400.00 --down --step sleep 0.05 --step swipe --start-x 1.00 --start-y 400.00 \
                 --end-x 320.00 --end-y 400.00 --duration 0.3 --step touch -x 320.00 -y 400.00 --up",
                "drag --start-x 80.00 --start-y 120.00 --end-x 20.00 --end-y 120.00 --duration 0.3",
                "swipe --start-x 200 --start-y 560 --end-x 200 --end-y 240 --duration 0.3 --post-delay 0.15",
                "batch --step sleep 0.3 --step key 42 --step sleep 0.05 --step sleep 0.3",
                "key-combo --modifiers 227,225 --key 4",
                "button siri --duration 1.5",
                "batch --step sleep 0.3 --step type 'it'\"'\"'s' --step sleep 0.3",
            ]
        );
        for (wrong, why) in [
            (json!({"type": "long_press"}), "needs 'label', 'id' or x and y"),
            (json!({"type": "press_key", "key": "f13"}), "must be one of"),
            (json!({"type": "press_button", "button": "volume_up"}), "need a physical iPhone"),
            (json!({"type": "rotate_gesture"}), "works on an iPhone only"),
            (json!({"type": "edge_swipe", "edge": "middle"}), "edge must be"),
            (json!({"type": "edge_swipe", "at": "middle"}), "could not convert string to float: 'middle'"),
            (json!({"type": "swipe", "direction": "sideways"}), "swipe needs from/to or direction"),
            (json!({"type": "set_permission", "service": "photos"}), "needs action"),
            (json!({"type": "fly"}), "unsupported action type 'fly'"),
            (json!({"type": "drag", "from": {}, "to": [1, 2]}), "needs x/y, an [x, y] point or a selector"),
        ] {
            assert!(go(&mut s, wrong).unwrap_err().contains(why));
        }
    }

    #[test]
    fn edges_start_one_point_inside() {
        let s = Frame { x: 0.0, y: 0.0, w: 400.0, h: 800.0 };
        assert_eq!(edge_points("top", 0.9, 0.5, &s), Ok(((360.0, 1.0), (360.0, 400.0))));
        assert_eq!(edge_points("bottom", 0.5, 0.25, &s), Ok(((200.0, 799.0), (200.0, 600.0))));
        assert_eq!(edge_points("right", 0.25, 0.5, &s), Ok(((399.0, 200.0), (200.0, 200.0))));
    }

    #[test]
    fn scrolling_stops_at_the_selector_or_the_end() {
        let row = node("Cell", "Proxy", [0, 600, 400, 44]);
        let mut s = sim(&[&[app()], &[app()], &[app(), row]]);
        go(&mut s, json!({"type": "scroll_to", "label": "Proxy"})).unwrap();
        assert_eq!(told().len(), 2);
        let mut s = sim(&[&[app()]]);
        let ended = go(&mut s, json!({"type": "scroll_to", "label": "No"})).unwrap_err();
        assert!(ended.starts_with(
            "'No' not found after 2 swipes; the screen stopped moving (end of the list); visible labels: [App]"
        ));
        assert_eq!(told().len(), 2);
        let mut s = sim(&[&[app()]]);
        assert!(
            go(&mut s, json!({"type": "scroll_to", "label": "No", "max_swipes": 1}))
                .unwrap_err()
                .contains("after 1 swipes;")
        );
    }

    #[test]
    fn a_switch_is_touched_only_when_it_is_the_other_way() {
        let switch = |v: i64| {
            let mut n = node("CheckBox", "Wi-Fi", [0, 100, 300, 40]);
            n["AXValue"] = json!(v);
            n
        };
        let on = json!({"type": "set_switch", "label": "Wi-Fi", "on": true});
        let mut s = sim(&[&[switch(1)]]);
        assert_eq!(go(&mut s, on.clone()), Ok(Some(json!({"toggled": false}))));
        let mut s = sim(&[&[switch(0)], &[switch(1)]]);
        assert_eq!(go(&mut s, on), Ok(Some(json!({"toggled": true}))));
        assert_eq!(told(), ["touch -x 264.00 -y 120.00 --down --up --delay 0.3"]);
    }

    #[test]
    fn a_slider_s_thumb_is_dragged_when_axe_missed() {
        let slider = |v: &str| {
            let mut n = node("Slider", "", [0, 100, 228, 40]);
            n["AXUniqueId"] = json!("size");
            n["AXValue"] = json!(v);
            n
        };
        let mut s = sim(&[&[slider("50%")], &[slider("33%")], &[slider("50%")]]);
        assert_eq!(
            go(&mut s, json!({"type": "set_slider", "id": "size", "percent": 50})),
            Ok(Some(json!({"percent": 50.0})))
        );
        let all = told();
        assert_eq!(all[0], "slider --id size --element-type Slider --value 50");
        assert!(all[1].starts_with("drag --start-x 80.00 --start-y 120.00 --end-x 114.00"));
        assert!(
            go(&mut s, json!({"type": "set_slider", "id": "size", "value": 2}))
                .unwrap_err()
                .contains("percent must be 0-100")
        );
    }

    #[test]
    fn a_wheel_is_turned_to_its_row() {
        let wheel = |v: Value| {
            let mut n = node("Slider", "", [0, 100, 300, 120]);
            n["AXValue"] = v;
            n
        };
        let volume = wheel(json!(0.5));
        let tree = |v: i64| vec![volume.clone(), wheel(json!(v))];
        let mut s = sim(&[&tree(0), &tree(1), &tree(2)]);
        assert_eq!(go(&mut s, json!({"type": "set_picker", "index": 2})), Ok(Some(json!({"steps": 2}))));
        assert!(told()[0].starts_with("drag --start-x 150.00 --start-y 160.00 --end-x 150.00 --end-y 126.00"));
        let mut s = sim(&[&[wheel(json!("May"))]]);
        let never = go(&mut s, json!({"type": "set_picker", "option": "June", "max_steps": 1})).unwrap_err();
        assert_eq!((never.as_str(), told().len()), ("picker never showed 'June'; it shows 'May'", 3));
    }

    #[test]
    fn values_and_counts_are_asserted() {
        let text = |label: &str, y: i64| node("StaticText", label, [0, y, 50, 20]);
        let mut field = node("TextField", "count", [0, 100, 50, 20]);
        field["AXValue"] = json!(0);
        let mut s = sim(&[&[field, text("$9", 300), text("$5", 500), text("$5", 500)]]);
        go(&mut s, json!({"type": "assert_value", "label": "count", "equals": "0"})).unwrap();
        go(&mut s, json!({"type": "assert_value", "label_contains": "$", "attribute": "label", "equals": "$9"}))
            .unwrap();
        let wrong =
            go(&mut s, json!({"type": "assert_value", "label": "count", "equals": "7", "timeout": 0.01})).unwrap_err();
        assert!(
            wrong.starts_with("value is '0', expected '7' after 0.01s; visible labels: [count (TextField)"),
            "{wrong}"
        );
        assert!(go(&mut s, json!({"type": "assert_value", "label": "count"})).unwrap_err().contains("needs equals"));
        assert_eq!(
            go(&mut s, json!({"type": "assert_count", "label_contains": "$", "count": 2})),
            Ok(Some(json!({"count": 2})))
        );
        let few =
            go(&mut s, json!({"type": "assert_count", "label_contains": "$", "min": 3, "timeout": 0.01})).unwrap_err();
        assert!(few.starts_with("2 nodes matched, expected at least 3 after 0.01s"));
    }

    #[test]
    fn what_is_gone_and_what_must_not_come() {
        let (shown, gone) = (app(), node("Button", "Bye", [0, 0, 10, 10]));
        let mut s = sim(&[&[gone.clone()], std::slice::from_ref(&shown)]);
        go(&mut s, json!({"type": "wait_absent", "label": "Bye"})).unwrap();
        let stays = go(&mut s, json!({"type": "wait_absent", "label": "App", "timeout": 0.01})).unwrap_err();
        assert_eq!(stays, "'App' is still on screen after 0.01s; visible labels: [App (Application)]");
        go(&mut s, json!({"type": "assert_absent", "label": "Bye", "seconds": 0.01})).unwrap();
        let came = go(&mut s, json!({"type": "assert_absent", "label": "App", "seconds": 0.01})).unwrap_err();
        assert_eq!(came, "'App' appeared while asserting absence; visible labels: [App]");
    }

    #[test]
    fn the_nearest_is_tapped_again_once_what_came_up_is_away() {
        let (near, anchor) = (node("Button", "Add", [0, 100, 10, 10]), node("StaticText", "Milk", [50, 100, 10, 10]));
        let far = node("Button", "Add", [0, 500, 10, 10]);
        let page = [far, near, anchor];
        let popup = [node("Button", "Close", [0, 700, 10, 10])];
        let done = [node("StaticText", "Added", [0, 0, 10, 10])];
        let mut s = sim(&[&page, &popup, &page, &done]);
        let tap = json!({"type": "tap_nearest", "target": {"label": "Add"}, "anchor": {"label": "Milk"}, "success": {"label": "Added"},
            "dismiss": {"label": "Close"}});
        go(&mut s, tap).unwrap();
        assert_eq!(taps(), ["tap -x 5.00 -y 105.00", "tap -x 5.00 -y 705.00", "tap -x 5.00 -y 105.00"]);
    }

    fn prompt(title: &str) -> Vec<Value> {
        vec![
            node("Application", " ", [0, 0, 402, 874]),
            node("Sheet", title, [41, 344, 320, 214]),
            node("Button", "Allow", [205, 494, 140, 48]),
        ]
    }

    #[test]
    fn an_alert_s_button_is_tapped_or_found_tapped() {
        let home = [app(), node("Button", "Allow", [16, 208, 370, 52])];
        let allow = json!({"type": "tap_alert", "button": "Allow", "timeout": 0.05, "optional": true});
        let mut s = sim(&[&prompt("P")]);
        assert_eq!(go(&mut s, allow.clone()), Ok(Some(json!({"alert": "P", "system": true}))));
        assert!(s.alerts.is_empty());
        assert_eq!(taps(), ["tap -x 275.00 -y 518.00"]);
        let mut s = sim(&[&home]);
        assert_eq!(go(&mut s, allow.clone()), Ok(Some(json!({"skipped": true}))));
        let must = json!({"type": "tap_alert", "button": "Allow", "timeout": 0.01});
        assert!(go(&mut s, must).unwrap_err().starts_with("no alert with a 'Allow' button: timed out"));
        let mut s = sim(&[&prompt("P"), &home]);
        let result = s.execute(&allow, Path::new("/tmp"), 1, &[json!("Allow")], false, "").unwrap().unwrap();
        assert_eq!((result["auto_tapped"].clone(), taps().len()), (json!(true), 1));
    }

    #[test]
    fn a_wait_taps_a_declared_prompt_away() {
        let home = [node("Button", "Home", [0, 0, 50, 50])];
        let mut s = sim(&[&prompt("Track?"), &home]);
        s.step = "02_wait".into();
        let rules = [json!({"title_contains": "track", "tap": "Allow"})];
        s.execute(&json!({"type": "wait", "label": "Home"}), Path::new("/tmp"), 1, &rules, false, "").unwrap();
        assert_eq!(*s.auto_tapped.borrow(), [json!({"step": "02_wait", "alert": "Track?", "button": "Allow"})]);
        let mut s = sim(&[&prompt("Track?"), &home]);
        s.hierarchy(0.0).unwrap();
        assert_eq!(s.alerts, [("Track?".to_owned(), "prepare".to_owned())]);
    }

    #[test]
    fn a_field_found_by_its_old_text_is_found_again() {
        let field = |v: &str| {
            let mut n = node("TextField", "", [0, 100, 100, 40]);
            n["AXValue"] = json!(v);
            n
        };
        let mut s = sim(&[&[field("a@b.c")], &[field("Email")]]);
        let cleared = go(&mut s, json!({"type": "clear_text", "value": "a@b.c", "element_type": "TextField"}));
        // What the old text found is not told: it has none now.
        assert_eq!(cleared, Ok(Some(json!({"value": ""}))));
        assert!(told().iter().any(|t| t.contains("key-combo --modifiers 227 --key 4")));
    }

    #[test]
    fn a_gesture_waits_for_the_screen_to_rest() {
        let mut s = sim(&[&[app()]]);
        let tap = json!({"type": "tap_point", "x": 1, "y": 1});
        let rested = s.execute(&tap, Path::new("/tmp"), 1, &[], true, "");
        assert_eq!(rested, Ok(Some(json!({"settled": true}))));
        assert_eq!(
            s.execute(
                &json!({"type": "tap_point", "x": 1, "y": 1, "settle": false}),
                Path::new("/tmp"),
                1,
                &[],
                true,
                ""
            ),
            Ok(None)
        );
    }

    #[test]
    fn the_system_is_told_through_simctl() {
        let mut s = sim(&[&[app()]]);
        go(&mut s, json!({"type": "set_location", "latitude": 10.5, "longitude": 106})).unwrap();
        go(&mut s, json!({"type": "status_bar", "time": "9:41", "battery_level": 100})).unwrap();
        go(&mut s, json!({"type": "launch", "launch_arguments": ["-a", 1]})).unwrap();
        go(&mut s, json!({"type": "terminate", "app": "a.b"})).unwrap();
        go(&mut s, json!({"type": "set_permission", "action": "grant", "service": "photos"})).unwrap();
        let calls: Vec<String> = proc::tests::calls().iter().map(|c| c[2..].join(" ")).collect();
        assert_eq!(
            calls,
            [
                "location SIM set 10.5,106",
                "status_bar SIM override --time 9:41 --battery_level 100".replace("_level", "Level").as_str(),
                "launch SIM com.x -a 1",
                "terminate SIM a.b",
                "privacy SIM grant photos com.x",
            ]
        );
        let pasted = go(&mut s, json!({"type": "set_clipboard", "text": "x", "timeout": 0.01})).unwrap_err();
        assert!(pasted.contains("did not reach the simulator's pasteboard"));
        assert!(
            go(&mut s, json!({"type": "assert_clipboard", "equals": "x", "timeout": 0.01}))
                .unwrap_err()
                .starts_with("clipboard is ''")
        );
        assert!(go(&mut s, json!({"type": "status_bar"})).is_err());
    }
}
