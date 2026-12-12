//! The accessibility nodes AXe reports, and the rules by which a selector names them.

use serde_json::{Map, Value, json};

use super::proc::{dumps, float, plain, rounded, truthy};
use crate::phone::Result;
use crate::screen::{Frame, SELECTOR_KEYS};
use crate::uimap;

/// The nodes of a describe-ui tree, parents first, without their children.
pub(crate) fn flatten(tree: Value, into: &mut Vec<Value>) {
    match tree {
        Value::Object(mut node) => {
            let named = ["type", "AXLabel", "children"].iter().any(|k| node.contains_key(*k));
            let children = node.remove("children");
            if named {
                into.push(Value::Object(node));
            }
            if let Some(children) = children {
                flatten(children, into);
            }
        }
        Value::Array(list) => list.into_iter().for_each(|child| flatten(child, into)),
        _ => {}
    }
}

/// Its frame, when all of it is known.
pub(crate) fn frame(node: &Value) -> Option<Frame> {
    let f = node.get("frame")?;
    let n = |k: &str| f.get(k).filter(|v| !v.is_null()).and_then(|v| float(v).ok());
    Some(Frame { x: n("x")?, y: n("y")?, w: n("width")?, h: n("height")? })
}

/// One number of its frame.
pub(crate) fn edge(node: &Value, key: &str, default: f64) -> f64 {
    node["frame"].get(key).and_then(|v| float(v).ok()).unwrap_or(default)
}

pub(crate) fn center(node: &Value) -> Result<(f64, f64)> {
    frame(node).map(|f| f.mid()).ok_or("selected node has no tappable frame".into())
}

pub(crate) fn tappable(node: &Value) -> bool {
    edge(node, "width", 0.0) > 0.0 && edge(node, "height", 0.0) > 0.0
}

pub(crate) fn kind(node: &Value) -> &str {
    let text = |k: &str| node[k].as_str().filter(|s| !s.is_empty());
    text("type").or(text("AXRole")).unwrap_or_default()
}

/// An attribute as text; a number 0 is "0".
pub(crate) fn text(node: &Value, key: &str) -> String {
    match node.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(v) => plain(v),
    }
}

pub(crate) fn label(node: &Value) -> String {
    text(node, "AXLabel").trim().to_owned()
}

fn inside(node: &Value, container: &Value) -> bool {
    let (Some(i), Some(o)) = (frame(node), frame(container)) else { return false };
    o.x <= i.x && o.y <= i.y && i.x + i.w <= o.x + o.w && i.y + i.h <= o.y + o.h
}

fn within((x, y): (f64, f64), f: &Frame) -> bool {
    f.x <= x && x <= f.x + f.w && f.y <= y && y <= f.y + f.h
}

pub(crate) fn sorted<'a>(nodes: impl IntoIterator<Item = &'a Value>, keys: &[&str]) -> Vec<&'a Value> {
    let mut nodes: Vec<&Value> = nodes.into_iter().collect();
    let place = |n: &Value| keys.iter().map(|k| edge(n, k, 0.0)).collect::<Vec<_>>();
    nodes.sort_by(|a, b| place(a).partial_cmp(&place(b)).unwrap_or(std::cmp::Ordering::Equal));
    nodes
}

/// The frame of the application's node, which spans the screen; without one, the largest that starts on screen (a
/// scroll view's content can be taller than the screen and start far above it).
pub(crate) fn screen_frame(nodes: &[Value]) -> Frame {
    let lenient = |n: &Value| Frame {
        x: edge(n, "x", 0.0),
        y: edge(n, "y", 0.0),
        w: edge(n, "width", 0.0),
        h: edge(n, "height", 0.0),
    };
    let mut frames: Vec<Frame> = nodes.iter().filter(|n| kind(n) == "Application").map(lenient).collect();
    if frames.is_empty() {
        frames = nodes.iter().map(lenient).filter(|f| f.x >= 0.0 && f.y >= 0.0).collect();
    }
    let mut largest = Frame::default();
    for f in frames {
        if f.w * f.h > largest.w * largest.h {
            largest = f;
        }
    }
    largest
}

/// The ones whose centre is on screen first: a tap on one above it misses.
pub(crate) fn on_screen_first<'a>(found: Vec<&'a Value>, nodes: &[Value]) -> Vec<&'a Value> {
    let screen = screen_frame(nodes);
    if screen.w == 0.0 || screen.h == 0.0 {
        return found;
    }
    let (mut shown, hidden): (Vec<_>, Vec<_>) =
        found.into_iter().partition(|n| center(n).is_ok_and(|c| within(c, &screen)));
    shown.extend(hidden);
    shown
}

/// Equal ones mean nothing moved.
pub(crate) fn signature(nodes: &[Value]) -> String {
    let parts: Vec<String> = sorted(nodes, &["y", "x"])
        .iter()
        .map(|n| {
            let frame = ["x", "y", "width", "height"].map(|k| format!("{:.0}", edge(n, k, 0.0)));
            format!("{}/{}/{}", text(n, "AXLabel"), kind(n), frame.join(","))
        })
        .collect();
    parts.join("|")
}

/// One node per box on screen: a text is nested in containers of the same frame.
pub(crate) fn deduped<'a>(nodes: Vec<&'a Value>) -> Vec<&'a Value> {
    let mut seen = Vec::new();
    let mut unique = Vec::new();
    for n in nodes {
        let key = ["x", "y", "width", "height"].map(|k| edge(n, k, 0.0).round_ties_even() as i64);
        if !seen.contains(&key) {
            seen.push(key);
            unique.push(n);
        }
    }
    unique
}

// MARK: - Dumps

/// What a flow's author needs of a node.
fn compact(node: &Value) -> Value {
    let mut c = Map::new();
    for (key, source) in [("label", "AXLabel"), ("type", "type"), ("id", "AXUniqueId"), ("value", "AXValue")] {
        let value = text(node, source);
        if !value.is_empty() {
            c.insert(key.into(), json!(value));
        }
    }
    if node["enabled"] == false {
        c.insert("enabled".into(), json!(false));
    }
    if let Some(f) = frame(node) {
        let [x, y, w, h] = [f.x, f.y, f.w, f.h].map(|n| rounded(n, 1));
        c.insert("frame".into(), json!({"x": x, "y": y, "width": w, "height": h}));
        c.insert("center".into(), json!([rounded(x + w / 2.0, 1), rounded(y + h / 2.0, 1)]));
    }
    Value::Object(c)
}

pub(crate) fn write_dump(path: &std::path::Path, nodes: &[Value]) -> Result<()> {
    let nodes = Value::Array(nodes.iter().map(compact).collect());
    let first = ["label", "type", "id", "value", "enabled", "frame", "center", "x", "y", "width", "height"];
    std::fs::write(path, super::proc::pretty(&nodes, &first) + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

/// From the top left, without clocks, batteries and scroll bars.
pub(crate) fn visible_labels(nodes: &[Value], limit: usize) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for n in sorted(nodes, &["y", "x"]) {
        let l = label(n);
        if labels.len() < limit
            && !l.is_empty()
            && !uimap::is_noise(&l)
            && !uimap::is_scroll_bar(&l)
            && !labels.contains(&l)
        {
            labels.push(l);
        }
    }
    labels
}

/// [`visible_labels`] with each one's type: "Add Widget (StaticText)" is not for `tap_label`.
pub(crate) fn typed_labels(nodes: &[Value], limit: usize) -> Vec<String> {
    let ordered = sorted(nodes, &["y", "x"]);
    let typed = |l: String| {
        let kind = ordered.iter().find(|n| label(n) == l).map_or("", |n| kind(n));
        if kind.is_empty() { l } else { format!("{l} ({kind})") }
    };
    visible_labels(nodes, limit).into_iter().map(typed).collect()
}

// MARK: - Selectors

pub(crate) fn has_selector(action: &Value) -> bool {
    SELECTOR_KEYS.iter().any(|k| action.get(k).is_some())
}

/// What of an action is its selector.
pub(crate) fn selector_of(action: &Value, default_type: Option<&str>) -> Value {
    let mut selector: Map<String, Value> =
        SELECTOR_KEYS.iter().filter_map(|k| Some(((*k).to_owned(), action.get(k)?.clone()))).collect();
    if let Some(t) = default_type {
        selector.entry("element_type").or_insert_with(|| json!(t));
    }
    Value::Object(selector)
}

pub(crate) fn without(selector: &Value, key: &str) -> Value {
    let mut selector = selector.clone();
    if let Some(m) = selector.as_object_mut() {
        m.remove(key);
    }
    selector
}

pub(crate) fn matches(node: &Value, selector: &Value) -> bool {
    let wanted = |k: &str| selector.get(k).filter(|v| !v.is_null());
    if wanted("label").is_some_and(|v| node.get("AXLabel") != Some(v))
        || wanted("id").is_some_and(|v| node.get("AXUniqueId") != Some(v))
        || wanted("value").is_some_and(|v| plain(&node["AXValue"]) != plain(v))
        || (wanted("label_is_empty").is_some_and(truthy) && truthy(&node["AXLabel"]))
        || wanted("label_contains").is_some_and(|v| !text(node, "AXLabel").contains(&plain(v)))
        || wanted("element_type").is_some_and(|v| v.as_str() != Some(kind(node)))
        || wanted("enabled").is_some_and(|v| node.get("enabled").is_none_or(truthy) != truthy(v))
    {
        return false;
    }
    [("x", -1.0), ("y", -1.0), ("width", 0.0), ("height", 0.0)].iter().all(|(name, default)| {
        let limit = |side: &str| selector["frame"].get(format!("{side}_{name}")).and_then(|v| float(v).ok());
        let actual = edge(node, name, *default);
        limit("min").is_none_or(|v| actual >= v) && limit("max").is_none_or(|v| actual <= v)
    })
}

pub(crate) fn all<'a>(nodes: &'a [Value], selector: &Value) -> Vec<&'a Value> {
    nodes.iter().filter(|n| matches(n, selector)).collect()
}

/// Why a selector may have missed: the label under another type, or one much like it.
pub(crate) fn hints(selector: &Value, nodes: &[Value]) -> String {
    let Some(wanted) = [&selector["label"], &selector["label_contains"]].into_iter().find(|v| truthy(v)) else {
        return String::new();
    };
    let wanted = plain(wanted);
    if let (Some(label), Some(expected)) = (selector.get("label"), selector["element_type"].as_str()) {
        let others: std::collections::BTreeSet<&str> = nodes
            .iter()
            .filter(|n| n.get("AXLabel") == Some(label))
            .map(kind)
            .filter(|k| !k.is_empty() && *k != expected)
            .collect();
        if !others.is_empty() {
            let others: Vec<&str> = others.into_iter().collect();
            return format!(
                "; '{wanted}' exists as {}, not {expected}: add element_type or use tap_first",
                others.join(", ")
            );
        }
    }
    let labels = visible_labels(nodes, 200);
    let mut close = close_matches(&wanted, &labels);
    let lower = wanted.to_lowercase();
    for l in &labels {
        if l.to_lowercase().contains(&lower) && !close.contains(l) {
            close.push(l.clone());
        }
    }
    close.truncate(3);
    if close.is_empty() { String::new() } else { format!("; closest labels: [{}]", close.join(", ")) }
}

/// The three most like `word`, as Python's difflib measures it.
fn close_matches(word: &str, labels: &[String]) -> Vec<String> {
    let word: Vec<char> = word.chars().collect();
    let mut scored: Vec<(f64, &String)> = labels
        .iter()
        .map(|l| {
            let other: Vec<char> = l.chars().collect();
            let total = other.len() + word.len();
            (if total == 0 { 1.0 } else { 2.0 * shared(&other, &word) as f64 / total as f64 }, l)
        })
        .filter(|(score, _)| *score >= 0.6)
        .collect();
    scored.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().take(3).map(|(_, l)| l.clone()).collect()
}

/// How many letters are in the longest runs both have, in order.
fn shared(a: &[char], b: &[char]) -> usize {
    let (mut best, mut at) = (0, (0, 0));
    let mut runs = vec![0; b.len() + 1];
    for i in 0..a.len() {
        for j in (0..b.len()).rev() {
            runs[j + 1] = if a[i] == b[j] { runs[j] + 1 } else { 0 };
        }
        for j in 0..b.len() {
            if runs[j + 1] > best {
                best = runs[j + 1];
                at = (i + 1 - best, j + 1 - best);
            }
        }
    }
    if best == 0 {
        return 0;
    }
    best + shared(&a[..at.0], &b[..at.1]) + shared(&a[at.0 + best..], &b[at.1 + best..])
}

/// What `tap_label` taps: the first match; else, without an `element_type` in the flow, the one node of any type with
/// that label (a text or picture that can be tapped).
pub(crate) fn tap_target<'a>(nodes: &'a [Value], selector: &Value, explicit_type: bool) -> Option<&'a Value> {
    let typed = on_screen_first(sorted(all(nodes, selector), &["y", "x"]), nodes);
    if let Some(first) = typed.first() {
        return Some(first);
    }
    if explicit_type {
        return None;
    }
    let loose = without(selector, "element_type");
    // The root's label is the app's name: a tap there would be one on the middle of the screen.
    let mut found =
        nodes.iter().filter(|n| matches(n, &loose) && tappable(n) && !["Application", "Window"].contains(&kind(n)));
    let first = found.next();
    if found.next().is_some() { None } else { first }
}

// MARK: - Alerts

/// Alerts on screen: AXe reports them as a Sheet whose buttons are inside its frame.
pub(crate) fn alert_sheets(nodes: &[Value]) -> Vec<&Value> {
    nodes.iter().filter(|n| ["Sheet", "Alert"].contains(&kind(n)) && tappable(n)).collect()
}

/// The root of SpringBoard's tree has a blank label; an app's has its name.
fn springboard(nodes: &[Value]) -> bool {
    nodes.first().is_some_and(|root| kind(root) == "Application" && label(root).is_empty())
}

/// The system's alert over the app: while one is up, the tree is SpringBoard's (measured on iOS 27).
pub(crate) fn system_alert(nodes: &[Value]) -> Option<&Value> {
    if springboard(nodes) { alert_sheets(nodes).first().copied() } else { None }
}

pub(crate) fn alert_title(sheet: &Value) -> String {
    let title = text(sheet, "AXLabel");
    if title.is_empty() { "system alert".into() } else { title }
}

/// A button in an alert, and the alert; never a button of the app's own page.
pub(crate) fn alert_button<'a>(nodes: &'a [Value], label: &str, system_only: bool) -> Option<(&'a Value, &'a Value)> {
    let sheets = if system_only { system_alert(nodes).into_iter().collect() } else { alert_sheets(nodes) };
    sheets.into_iter().find_map(|sheet| {
        let button =
            nodes.iter().find(|n| n["AXLabel"] == label && kind(n) == "Button" && tappable(n) && inside(n, sheet))?;
        Some((button, sheet))
    })
}

/// The declared prompt button to tap, and the alert it is in. A bare label also names a Button outside any sheet
/// (Safari's "Open in …?"), but not on the app's own screen.
pub(crate) fn prompt_target<'a>(nodes: &'a [Value], entries: &[Value]) -> Option<(&'a Value, Option<&'a Value>)> {
    if entries.is_empty() {
        return None;
    }
    let around = |b: &Value| alert_sheets(nodes).into_iter().find(|s| inside(b, s));
    let buttons: Vec<&Value> = nodes.iter().filter(|n| kind(n) == "Button").collect();
    let mut in_sheets: Vec<&Value> = Vec::new();
    for sheet in nodes.iter().filter(|n| kind(n) == "Sheet") {
        let Some(f) = frame(sheet) else { continue };
        let own: Vec<&Value> = buttons.iter().copied().filter(|b| center(b).is_ok_and(|c| within(c, &f))).collect();
        in_sheets.extend(&own);
        let names: Vec<String> = own.iter().map(|b| plain(&b["AXLabel"])).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        if let Some(choice) = crate::screen::prompt_choice(&text(sheet, "AXLabel"), &names, entries) {
            let button = own.into_iter().find(|b| b["AXLabel"] == choice.as_str())?;
            return Some((button, around(button)));
        }
    }
    if nodes.first().is_some_and(|root| kind(root) == "Application") && !springboard(nodes) {
        return None;
    }
    let button = buttons.into_iter().find(|b| {
        entries.iter().any(|e| e.is_string() && b.get("AXLabel") == Some(e))
            && !in_sheets.iter().any(|o| std::ptr::eq(*o, *b))
    })?;
    Some((button, around(button)))
}

// MARK: - Controls

/// iOS 27's switch is a CheckBox to AXe.
pub(crate) fn is_switch(node: &Value) -> bool {
    ["Switch", "CheckBox"].contains(&kind(node)) && ["0", "1"].contains(&text(node, "AXValue").as_str())
}

/// Not a scroll bar, which is a Slider too.
pub(crate) fn is_slider(node: &Value) -> bool {
    kind(node) == "Slider" && !uimap::is_scroll_bar(&text(node, "AXLabel"))
}

/// A picker's wheel; SwiftUI's is a Slider whose value is the row's number.
pub(crate) fn is_picker(node: &Value) -> bool {
    ["PickerWheel", "Picker", "Slider"].contains(&kind(node)) && !uimap::is_scroll_bar(&text(node, "AXLabel"))
}

/// Where a slider is: UIKit says "50%", SwiftUI 0.5. `None` for a stepped slider's number.
pub(crate) fn slider_percent(node: &Value) -> Option<f64> {
    let value = text(node, "AXValue");
    let (number, percent) = value.trim().strip_suffix('%').map_or((value.trim(), false), |n| (n.trim_end(), true));
    let number =
        number.parse::<f64>().ok().filter(|_| number.bytes().all(|b| b.is_ascii_digit() || b"-.".contains(&b)))?;
    if percent {
        return Some(number);
    }
    (0.0..=1.0).contains(&number).then_some(number * 100.0)
}

pub(crate) fn is_keyboard_key(node: &Value) -> bool {
    kind(node) == "Button"
        && node["AXUniqueId"].as_str().is_some_and(|id| ["Return", "delete", "shift", "space"].contains(&id))
}

/// A field `clear_text` can empty; not a caption with the same label.
pub(crate) fn text_field(node: &Value, selector: &Value) -> bool {
    if truthy(selector) && !matches(node, selector) {
        return false;
    }
    selector.get("element_type").is_some()
        || ["TextField", "SecureTextField", "SearchField", "TextView"].contains(&kind(node))
}

/// A wide switch is a SwiftUI row, which flips only near its trailing edge.
pub(crate) fn switch_point(node: &Value) -> Result<(f64, f64)> {
    let (x, y) = center(node)?;
    let width = edge(node, "width", 0.0);
    Ok((if width > 120.0 { edge(node, "x", 0.0) + width - 36.0 } else { x }, y))
}

/// Labels as the result lines print them.
pub(crate) fn listed(labels: &[String]) -> String {
    dumps(&json!(labels))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn node(kind: &str, label: &str, frame: [i64; 4]) -> Value {
        let [x, y, w, h] = frame;
        json!({"type": kind, "AXLabel": label, "frame": {"x": x, "y": y, "width": w, "height": h}})
    }

    fn sheet(title: &str, buttons: &[&str]) -> Vec<Value> {
        let mut nodes = vec![node("Application", " ", [0, 0, 402, 874]), node("Sheet", title, [40, 300, 320, 214])];
        nodes.extend(buttons.iter().zip(0..).map(|(b, i)| node("Button", b, [60 + i * 100, 400, 90, 40])));
        nodes
    }

    const TRACKING: &str = "Allow “App” to track your activity across other companies’ apps and websites?";
    const NOTIFICATIONS: &str = "“App” Would Like to Send You Notifications";

    #[test]
    fn a_tree_is_read_flat() {
        let tree =
            json!([{"type": "Application", "frame": {"x": 0}, "children": [{"type": "Button", "AXLabel": "Go"}]}]);
        let mut nodes = Vec::new();
        flatten(tree, &mut nodes);
        assert_eq!(nodes.iter().map(kind).collect::<Vec<_>>(), ["Application", "Button"]);
        let mut go = node("Button", "Go", [1, 2, 4, 4]);
        go["AXUniqueId"] = json!("go");
        go["AXValue"] = json!(1);
        let frame = json!({"x": 1.0, "y": 2.0, "width": 4.0, "height": 4.0});
        assert_eq!(
            compact(&go),
            json!({"label": "Go", "type": "Button", "id": "go", "value": "1", "frame": frame, "center": [3.0, 4.0]})
        );
        assert_eq!(compact(&json!({"type": "Other"})), json!({"type": "Other"}));
    }

    #[test]
    fn labels_are_in_screen_order_and_without_noise() {
        let at = |l: &str, y: i64| node("Button", l, [0, y, 1, 1]);
        let nodes = [
            at("B", 50),
            at("A", 10),
            at("B", 90),
            at("14:22", 0),
            at("100%", 0),
            at("", 0),
            at("Vertical scroll bar, 2 pages", 5),
        ];
        assert_eq!(visible_labels(&nodes, 40), ["A", "B"]);
        assert_eq!(typed_labels(&nodes, 1), ["A (Button)"]);
    }

    #[test]
    fn selectors_match() {
        let cell = node("Cell", "Office, No Internet Connection", [0, 0, 1, 1]);
        assert!(
            matches(&cell, &json!({"label_contains": "Office"}))
                && !matches(&cell, &json!({"label_contains": "Office 2G"}))
        );
        let switch = json!({"AXLabel": "Wi-Fi", "AXUniqueId": "wifi", "AXValue": 1, "type": "Switch"});
        assert!(
            matches(&switch, &json!({"id": "wifi", "value": "1", "element_type": "Switch"}))
                && !matches(&switch, &json!({"id": "other"}))
        );
        let off = json!({"AXLabel": "Pay", "enabled": false});
        assert!(matches(&off, &json!({"label": "Pay", "enabled": false})) && !matches(&off, &json!({"enabled": true})));
        assert!(matches(&cell, &json!({"frame": {"min_x": 0}})) && !matches(&cell, &json!({"frame": {"min_y": 400}})));
    }

    #[test]
    fn a_miss_is_explained() {
        let texts =
            [node("StaticText", "Add Widget", [0, 10, 1, 1]), node("StaticText", "Widget Gallery", [0, 20, 1, 1])];
        let missed = hints(&json!({"label": "Add Widget", "element_type": "Button"}), &texts);
        assert!(missed.contains("exists as StaticText, not Button"));
        assert_eq!(hints(&json!({"label": "Widget gallery"}), &texts), "; closest labels: [Widget Gallery]");
        assert_eq!(hints(&json!({"label": "Zzz"}), &texts), "");
        assert_eq!(shared(&"abxcd".chars().collect::<Vec<_>>(), &"abcd".chars().collect::<Vec<_>>()), 4);
    }

    #[test]
    fn a_tap_prefers_what_is_on_screen_and_falls_back_to_one_text() {
        let app = node("Application", "", [0, 0, 400, 800]);
        let nodes = [app, node("Button", "Edit", [0, -300, 100, 40]), node("Button", "Edit", [0, 300, 100, 40])];
        let edit = json!({"label": "Edit", "element_type": "Button"});
        assert_eq!(tap_target(&nodes, &edit, false).map(|n| edge(n, "y", 0.0)), Some(300.0));
        let (a, b) = (node("StaticText", "Add", [0, 0, 10, 10]), node("Image", "Add", [0, 20, 10, 10]));
        let add = json!({"label": "Add", "element_type": "Button"});
        assert!(tap_target(&[a.clone()], &add, false).is_some() && tap_target(&[a.clone()], &add, true).is_none());
        assert!(tap_target(&[a, b], &add, false).is_none());
        let root = [node("Application", "Add", [0, 0, 400, 800])];
        assert!(tap_target(&root, &add, false).is_none());
    }

    #[test]
    fn the_screen_is_the_app_not_a_taller_page() {
        let nodes = [node("Group", "", [-16, -900, 434, 2400]), node("Application", "App", [0, 0, 400, 800])];
        assert_eq!(screen_frame(&nodes), Frame { x: 0.0, y: 0.0, w: 400.0, h: 800.0 });
        assert_eq!(screen_frame(&nodes[..1]), Frame::default());
    }

    #[test]
    fn a_system_alert_is_not_the_app_s_own() {
        let prompt = sheet(NOTIFICATIONS, &["Don’t Allow", "Allow"]);
        assert!(system_alert(&prompt).is_some() && alert_button(&prompt, "Allow", true).is_some());
        let mut own = sheet("Confirm", &["OK"]);
        own[0]["AXLabel"] = json!("App");
        assert!(
            system_alert(&own).is_none()
                && alert_button(&own, "OK", false).is_some()
                && alert_button(&own, "OK", true).is_none()
        );
        let plain = [node("Application", "App", [0, 0, 402, 874]), node("Button", "Allow", [16, 208, 370, 52])];
        assert!(alert_button(&plain, "Allow", false).is_none() && prompt_target(&plain, &[json!("Allow")]).is_none());
    }

    #[test]
    fn a_prompt_is_answered_by_its_rule() {
        let rules = [
            json!({"title_contains": "notifications", "tap": "Allow"}),
            json!({"title_contains": "track", "tap": "Ask App Not to Track"}),
        ];
        let tapped = |nodes: &[Value], rules: &[Value]| prompt_target(nodes, rules).map(|(b, _)| label(b));
        assert_eq!(
            tapped(&sheet(TRACKING, &["Ask App Not to Track", "Allow"]), &rules).as_deref(),
            Some("Ask App Not to Track")
        );
        assert_eq!(tapped(&sheet(NOTIFICATIONS, &["Don’t Allow", "Allow"]), &rules).as_deref(), Some("Allow"));
        let location = [json!({"title_contains": "Location", "tap": "Always Allow"}), json!("Don’t Allow")];
        assert_eq!(
            tapped(&sheet("Allow “App” to use your location?", &["Allow Once", "Don’t Allow"]), &location),
            None
        );
        let bare = [json!("Allow"), json!("Don’t Allow")];
        assert_eq!(tapped(&sheet(NOTIFICATIONS, &["Don’t Allow", "Allow"]), &bare).as_deref(), Some("Allow"));
    }

    #[test]
    fn controls_are_told_apart() {
        let value = |v: Value| json!({"type": "Slider", "AXValue": v});
        assert_eq!(
            [json!("50%"), json!(0.25), json!(0), json!("3")].map(|v| slider_percent(&value(v))),
            [Some(50.0), Some(25.0), Some(0.0), None]
        );
        let wide = node("CheckBox", "Wi-Fi", [0, 100, 300, 40]);
        assert_eq!(switch_point(&wide), Ok((264.0, 120.0)));
        assert!(!is_slider(&node("Slider", "Vertical scroll bar, 2 pages", [0, 0, 1, 1])));
        assert!(
            text_field(&node("TextField", "Email", [0, 0, 1, 1]), &json!({}))
                && !text_field(&node("StaticText", "Email", [0, 0, 1, 1]), &json!({"label": "Email"}))
        );
    }
}
