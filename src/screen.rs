//! One read of the screen as the flow engine sees it: nodes, and the rules by which
//! a selector names them.

use std::collections::HashSet;

use ictl_ax::Element;
use ictl_ax::tree::trait_bit;
use serde_json::{Map, Value, json};

pub const SELECTOR_KEYS: [&str; 8] =
    ["label", "label_contains", "label_is_empty", "id", "value", "element_type", "enabled", "frame"];

/// What floats over a page's content: an element whose centre is under one cannot be tapped there.
const BARS: [&str; 5] = ["NavigationBar", "TabBar", "Toolbar", "SearchField", "Keyboard"];

/// Measured on iOS 27.2.1, the field at y 866: a touch at 815 is lost, one at 796 arrives.
const SEARCH_FADE: f64 = 62.0;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Frame {
    pub fn mid(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn key(&self) -> [i64; 4] {
        [self.x, self.y, self.w, self.h].map(|v| v.round() as i64)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Node {
    pub label: String,
    /// XCUIElementType name ("Other" for the ones it does not name).
    pub kind: &'static str,
    /// The XCUIElementType name itself.
    pub raw: &'static str,
    pub id: String,
    pub value: String,
    pub placeholder: String,
    pub enabled: bool,
    pub focused: bool,
    pub frame: Frame,
    pub cell: Option<Frame>,
    pub parent: Option<usize>,
    /// Drawn by SpringBoard over the app (an alert, a banner).
    pub overlay: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Screen {
    pub nodes: Vec<Node>,
    pub bounds: Frame,
    pub pid: i64,
    /// SpringBoard itself is in front.
    pub springboard: bool,
    /// Everything on screen was read: what is missing here is not there.
    pub complete: bool,
}

/// The type names.
fn kind_name(raw: &'static str) -> &'static str {
    match raw {
        "Button" | "StaticText" | "TextField" | "SecureTextField" | "TextView" | "SearchField" | "Image" | "Cell"
        | "Switch" | "RadioButton" | "Link" | "Tab" | "Alert" | "Slider" | "PickerWheel" | "Picker"
        | "Application" | "Window" => raw,
        _ => "Other",
    }
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| *c == '\n' || u32::from(*c) >= 0x20).collect::<String>()
}

impl Screen {
    pub fn new(app: &[Element], overlays: &[Element], web: &HashSet<i64>, springboard: bool) -> Self {
        let places = ictl_ax::node::placed(app, web);
        let mut screen = Screen { springboard, ..Default::default() };
        if let Some(root) = app.first() {
            screen.pid = root.pid();
            let (x, y, w, h) = root.frame.unwrap_or_default();
            screen.bounds = Frame { x, y, w, h };
        }
        screen.append(app, &places, false);
        // SpringBoard's status bar is not part of what it draws over the app.
        let mut shown: Vec<Option<(f64, f64, f64, f64)>> = Vec::with_capacity(overlays.len());
        for e in overlays {
            let parent_shown = e.parent.is_none_or(|p| shown.get(p).is_none_or(|f| f.is_some()));
            let bar = e.traits & trait_bit::STATUS_BAR != 0;
            shown.push((parent_shown && !bar).then(|| e.frame.unwrap_or_default()));
        }
        screen.append(overlays, &shown, true);
        screen
    }

    fn append(&mut self, elements: &[Element], places: &[Option<(f64, f64, f64, f64)>], overlay: bool) {
        let mut index: Vec<Option<usize>> = Vec::with_capacity(elements.len());
        for (e, place) in elements.iter().zip(places) {
            let Some((x, y, w, h)) = *place else {
                index.push(None);
                continue;
            };
            let raw = ictl_ax::node::kind(e);
            let frame = Frame { x, y, w, h };
            let parent = e.parent.and_then(|p| index.get(p).copied().flatten());
            let cell = if raw == "Cell" { Some(frame) } else { parent.and_then(|p| self.nodes[p].cell) };
            index.push(Some(self.nodes.len()));
            self.nodes.push(Node {
                label: clean(&e.label),
                kind: kind_name(raw),
                raw,
                id: clean(&e.identifier),
                value: clean(&e.value),
                placeholder: clean(&e.placeholder),
                enabled: e.enabled,
                focused: e.focused,
                frame,
                cell,
                parent,
                overlay,
            });
        }
    }

    /// The node's centre is on screen, and inside its own list row (a scrolled-away row's text reports a
    /// made-up frame).
    pub fn on_screen(&self, n: &Node) -> bool {
        let c = n.frame.mid();
        self.bounds.contains(c)
            && n.cell.is_none_or(|f| {
                Frame { x: f.x - 8.0, y: f.y - 8.0, w: f.w + 16.0, h: f.h + 16.0 }.contains(c)
            })
    }

    /// A control as wide as a list, whose label can be several texts joined.
    fn is_row(&self, n: &Node) -> bool {
        n.kind != "StaticText" && n.frame.w >= self.bounds.w * 0.6
    }

    fn matches(&self, n: &Node, s: &Map<String, Value>, row: bool) -> bool {
        let text = |k: &str| s.get(k).and_then(Value::as_str);
        if text("label").is_some_and(|v| {
            n.label != v && !(row && self.is_row(n) && n.label.strip_prefix(v).is_some_and(|rest| rest.starts_with(", ")))
        })
            || text("label_contains").is_some_and(|v| !n.label.contains(v))
            || text("id").is_some_and(|v| n.id != v)
            || s.get("value").is_some_and(|v| n.value != plain(v))
            || (s.get("label_is_empty").and_then(Value::as_bool) == Some(true) && !n.label.is_empty())
            || s.get("enabled").and_then(Value::as_bool).is_some_and(|v| n.enabled != v)
            || text("element_type").is_some_and(|v| !type_matches(n.kind, v) && n.raw != v)
        {
            return false;
        }
        if let Some(limits) = s.get("frame").and_then(Value::as_object) {
            for (name, actual) in [("x", n.frame.x), ("y", n.frame.y), ("width", n.frame.w), ("height", n.frame.h)] {
                let limit = |edge: &str| limits.get(&format!("{edge}_{name}")).and_then(Value::as_f64);
                if limit("min").is_some_and(|v| actual < v) || limit("max").is_some_and(|v| actual > v) {
                    return false;
                }
            }
        }
        n.frame.w > 0.0 && n.frame.h > 0.0 && self.on_screen(n)
    }

    /// The nodes `s` names. XCUITest lists a row's texts one by one ("iOS Version", "27.2.1"); here the row is one
    /// element, "iOS Version, 27.2.1": a label found nowhere as it is written also names such a row.
    fn found(&self, s: &Map<String, Value>) -> Vec<usize> {
        let with = |row| (0..self.nodes.len()).filter(|i| self.matches(&self.nodes[*i], s, row)).collect::<Vec<_>>();
        let exact = with(false);
        if exact.is_empty() && s.contains_key("label") { with(true) } else { exact }
    }

    /// Every match, in the order `keys` sort by (by default top to bottom, left to right).
    pub fn all(&self, s: &Map<String, Value>, keys: &[&str]) -> Vec<usize> {
        let mut found = self.found(s);
        let by = |i: usize| keys.iter().map(|k| self.axis(i, k)).collect::<Vec<f64>>();
        found.sort_by(|a, b| by(*a).partial_cmp(&by(*b)).unwrap_or(std::cmp::Ordering::Equal));
        found
    }

    pub fn first(&self, s: &Map<String, Value>) -> Option<usize> {
        self.all(s, &["y", "x"]).first().copied()
    }

    pub fn axis(&self, i: usize, key: &str) -> f64 {
        let f = &self.nodes[i].frame;
        match key {
            "x" => f.x,
            "width" => f.w,
            "height" => f.h,
            _ => f.y,
        }
    }

    /// The first full match, else, when the flow pinned no `element_type`, the one place that text is at
    /// (nested containers repeat it; the innermost is the one to tap).
    pub fn tap_target(&self, selector: &Map<String, Value>, explicit_type: bool) -> Option<usize> {
        if let Some(i) = self.first(selector) {
            return Some(i);
        }
        if explicit_type {
            return None;
        }
        let loose = without_type(selector);
        let mut found = self.found(&loose);
        found.retain(|i| !matches!(self.nodes[*i].kind, "Application" | "Window"));
        let places: HashSet<[i64; 4]> = found.iter().map(|i| self.nodes[*i].frame.key()).collect();
        if places.len() == 1 { found.last().copied() } else { None }
    }

    fn ancestors(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.nodes[i].parent, |p| self.nodes[*p].parent)
    }

    /// The one node `wanted` accepts in the smallest container of node `i` that has any.
    pub fn in_same_row(&self, i: usize, wanted: impl Fn(usize) -> bool) -> Option<usize> {
        let row = |a: usize| (0..self.nodes.len()).filter(|j| self.ancestors(*j).any(|p| p == a) && wanted(*j)).collect::<Vec<_>>();
        let found = self.ancestors(i).map(row).find(|f| !f.is_empty())?;
        if found.len() == 1 { Some(found[0]) } else { None }
    }

    /// Where to touch node `i`: its centre, or another point of it when a floating bar (iOS 27's search
    /// field, a tab bar) covers that; `None` when all of it is covered.
    pub fn touch_point(&self, i: usize) -> Option<(f64, f64)> {
        let n = &self.nodes[i];
        let (x, y) = n.frame.mid();
        if n.overlay || BARS.contains(&n.raw) || self.ancestors(i).any(|a| BARS.contains(&self.nodes[a].raw)) {
            return Some((x, y));
        }
        let covers: Vec<Frame> = (0..self.nodes.len())
            .filter(|j| BARS.contains(&self.nodes[*j].raw) && !self.ancestors(*j).any(|a| a == i))
            .map(|j| {
                let f = self.nodes[j].frame;
                // iOS 27's search bar at the bottom also swallows touches in the fade above it.
                if self.nodes[j].raw == "SearchField" && f.y > self.bounds.h * 0.6 {
                    let top = f.y - SEARCH_FADE;
                    return Frame { x: 0.0, y: top, w: self.bounds.w, h: self.bounds.h - top };
                }
                f
            })
            // a bar that fills the screen is a container, not a bar
            .filter(|f| f.h > 0.0 && f.h < self.bounds.h * 0.5)
            .collect();
        [0.5, 0.25, 0.75]
            .map(|part| (x, n.frame.y + n.frame.h * part))
            .into_iter()
            .find(|p| self.bounds.contains(*p) && !covers.iter().any(|c| c.contains(*p)))
    }

    pub fn labels(&self) -> Vec<String> {
        let mut order: Vec<&Node> = self.nodes.iter().filter(|n| !n.label.is_empty() && self.on_screen(n)).collect();
        order.sort_by(|a, b| (a.frame.y, a.frame.x).partial_cmp(&(b.frame.y, b.frame.x)).unwrap_or(std::cmp::Ordering::Equal));
        let mut seen = HashSet::new();
        order.into_iter().filter(|n| seen.insert(&n.label)).take(40).map(|n| n.label.clone()).collect()
    }

    /// A `dump`'s nodes.
    pub fn listing(&self) -> Vec<Value> {
        let mut order: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| {
                (!n.label.is_empty() || !n.id.is_empty() || n.kind != "Other")
                    && n.frame.w > 0.0
                    && n.frame.h > 0.0
                    && self.on_screen(n)
            })
            .collect();
        order.sort_by(|a, b| (a.frame.y, a.frame.x).partial_cmp(&(b.frame.y, b.frame.x)).unwrap_or(std::cmp::Ordering::Equal));
        order
            .into_iter()
            .take(200)
            .map(|n| {
                let f = n.frame.key();
                let mut entry = json!({"label": n.label, "type": n.kind,
                    "frame": {"x": f[0], "y": f[1], "width": f[2], "height": f[3]}});
                if !n.id.is_empty() {
                    entry["id"] = json!(n.id);
                }
                if !n.value.is_empty() {
                    entry["value"] = json!(n.value);
                }
                if !n.enabled {
                    entry["enabled"] = json!(false);
                }
                entry
            })
            .collect()
    }

    pub fn layout(&self) -> Vec<(&'static str, [i64; 4])> {
        self.nodes.iter().map(|n| (n.kind, n.frame.key())).collect()
    }

    pub fn keyboard_up(&self) -> bool {
        self.nodes.iter().any(|n| matches!(n.raw, "Keyboard" | "Key") && n.frame.h > 0.0 && self.on_screen(n))
    }

    /// The text field that has the keyboard.
    pub fn focused_field(&self) -> Option<&Node> {
        self.nodes.iter().find(|n| n.focused && type_matches(n.kind, "TextField"))
    }

    /// An alert's title and buttons: one the app shows, or a question SpringBoard asks over it.
    pub fn alert(&self) -> Option<(String, Vec<usize>)> {
        // What SpringBoard asks is on top of the app's own alert.
        let over: Vec<usize> = (0..self.nodes.len()).filter(|i| self.nodes[*i].overlay).collect();
        let asked = over.iter().any(|i| self.nodes[*i].kind == "Button");
        let inside: Vec<usize> = match self.nodes.iter().position(|n| n.raw == "Alert" && !n.overlay) {
            _ if asked => over,
            Some(a) => (0..self.nodes.len()).filter(|i| self.ancestors(*i).any(|p| p == a)).collect(),
            None => {
                if self.springboard && self.nodes.len() <= 14 && !self.nodes.iter().any(|n| matches!(n.raw, "Icon" | "Key" | "SecureTextField" | "Cell")) {
                    (1..self.nodes.len()).collect()
                } else {
                    return None;
                }
            }
        };
        let buttons: Vec<usize> = inside.iter().copied().filter(|i| self.nodes[*i].kind == "Button").collect();
        if buttons.is_empty() {
            return None;
        }
        let title = inside
            .iter()
            .map(|i| &self.nodes[*i])
            .find(|n| n.kind == "StaticText" && !n.label.is_empty())
            .map(|n| n.label.clone())
            .unwrap_or_default();
        Some((title, buttons))
    }
}

pub fn without_type(s: &Map<String, Value>) -> Map<String, Value> {
    let mut s = s.clone();
    s.remove("element_type");
    s
}

pub fn has_selector(s: &Map<String, Value>) -> bool {
    SELECTOR_KEYS.iter().any(|k| s.get(*k).is_some_and(|v| !v.is_null()))
}

/// A JSON value as the text Swift would print for it.
pub fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

pub fn type_matches(actual: &str, expected: &str) -> bool {
    match expected {
        "RadioButton" => matches!(actual, "Button" | "RadioButton"),
        "Heading" => matches!(actual, "StaticText" | "Other"),
        "TextField" => matches!(actual, "TextField" | "SecureTextField" | "TextView" | "SearchField"),
        _ => actual == expected,
    }
}

/// Which button answers a prompt.
pub fn prompt_choice(title: &str, buttons: &[&str], entries: &[Value]) -> Option<String> {
    let mut owned = false;
    for rule in entries.iter().filter_map(Value::as_object) {
        let Some(fragment) = rule.get("title_contains").and_then(Value::as_str) else { continue };
        if !title.to_lowercase().contains(&fragment.to_lowercase()) {
            continue;
        }
        owned = true;
        if let Some(tap) = rule.get("tap").and_then(Value::as_str).filter(|t| buttons.contains(t)) {
            return Some(tap.to_owned());
        }
    }
    if owned {
        return None;
    }
    entries.iter().filter_map(Value::as_str).find(|l| buttons.contains(l)).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(raw: &'static str, label: &str, (x, y, w, h): (f64, f64, f64, f64), parent: Option<usize>) -> Node {
        Node {
            label: label.into(),
            kind: kind_name(raw),
            raw,
            enabled: true,
            frame: Frame { x, y, w, h },
            parent,
            ..Default::default()
        }
    }

    fn screen(nodes: Vec<Node>) -> Screen {
        let mut all = vec![node("Application", "App", (0.0, 0.0, 400.0, 800.0), None)];
        all.extend(nodes);
        Screen { nodes: all, bounds: Frame { x: 0.0, y: 0.0, w: 400.0, h: 800.0 }, pid: 1, springboard: false, complete: true }
    }

    fn selector(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn a_selector_needs_every_key_and_an_on_screen_centre() {
        let s = screen(vec![
            node("Button", "Save", (10.0, 10.0, 50.0, 40.0), Some(0)),
            node("Button", "Save", (10.0, 900.0, 50.0, 40.0), Some(0)),
        ]);
        assert_eq!(s.all(&selector(json!({"label": "Save"})), &["y", "x"]), vec![1]);
        assert!(s.first(&selector(json!({"label": "Save", "element_type": "Cell"}))).is_none());
        assert!(s.first(&selector(json!({"label_contains": "av", "frame": {"max_y": 5}}))).is_none());
    }

    #[test]
    fn a_text_of_another_type_is_tapped_only_when_it_is_at_one_place() {
        let button = selector(json!({"label": "General", "element_type": "Button"}));
        let one = screen(vec![
            node("Cell", "General", (0.0, 100.0, 400.0, 50.0), Some(0)),
            node("StaticText", "General", (0.0, 100.0, 400.0, 50.0), Some(1)),
        ]);
        assert_eq!(one.tap_target(&button, false), Some(2));
        assert_eq!(one.tap_target(&button, true), None);
        let two = screen(vec![
            node("Cell", "General", (0.0, 100.0, 400.0, 50.0), Some(0)),
            node("StaticText", "General", (0.0, 300.0, 400.0, 50.0), Some(0)),
        ]);
        assert_eq!(two.tap_target(&button, false), None);
    }

    #[test]
    fn a_row_under_a_floating_search_field_is_touched_beside_it_or_not_at_all() {
        let s = screen(vec![
            node("Cell", "Hidden", (0.0, 720.0, 400.0, 40.0), Some(0)),
            node("Cell", "Half", (0.0, 600.0, 400.0, 80.0), Some(0)),
            node("Toolbar", "", (0.0, 690.0, 400.0, 80.0), Some(0)),
            node("SearchField", "Search", (10.0, 700.0, 380.0, 60.0), Some(3)),
        ]);
        assert_eq!(s.touch_point(1), None);
        assert_eq!(s.touch_point(2), Some((200.0, 620.0)));
        assert_eq!(s.touch_point(4), Some((200.0, 730.0)), "the bar's own element is not covered by it");
    }

    #[test]
    fn a_row_in_the_fade_above_the_bottom_search_field_is_touched_above_the_fade() {
        let s = screen(vec![
            node("Button", "General", (20.0, 640.0, 360.0, 52.0), Some(0)),
            node("SearchField", "", (28.0, 720.0, 344.0, 28.0), Some(0)),
        ]);
        assert_eq!(s.touch_point(1), Some((200.0, 653.0)));
    }

    #[test]
    fn a_label_names_the_row_that_starts_with_it_unless_it_is_there_as_written() {
        let row = node("Button", "Wi-Fi, Office", (0.0, 100.0, 400.0, 50.0), Some(0));
        let wifi = selector(json!({"label": "Wi-Fi"}));
        let s = screen(vec![row.clone(), node("Button", "Wi-Fi Calling, Off", (0.0, 150.0, 400.0, 50.0), Some(0))]);
        assert_eq!(s.all(&wifi, &["y"]), vec![1]);
        let text = node("StaticText", "Wi-Fi, then off", (0.0, 150.0, 400.0, 50.0), Some(0));
        let small = node("Button", "Wi-Fi, all", (0.0, 150.0, 90.0, 50.0), Some(0));
        assert!(screen(vec![text, small]).all(&wifi, &["y"]).is_empty());
        let s = screen(vec![row, node("StaticText", "Wi-Fi", (0.0, 20.0, 400.0, 50.0), Some(0))]);
        assert_eq!(s.all(&wifi, &["y"]), vec![2]);
    }

    #[test]
    fn a_rule_owns_its_prompt() {
        let entries = [json!({"title_contains": "track", "tap": "Ask App Not to Track"}), json!("Allow")];
        assert_eq!(prompt_choice("Allow to TRACK?", &["Allow"], &entries), None);
        assert_eq!(prompt_choice("Photos", &["Allow", "No"], &entries), Some("Allow".into()));
    }

    #[test]
    fn springboard_s_question_over_the_app_is_an_alert() {
        let mut s = screen(vec![node("Button", "Buy", (0.0, 0.0, 50.0, 50.0), Some(0))]);
        assert!(s.alert().is_none());
        for (raw, label) in [("StaticText", "Allow Photos?"), ("Button", "Allow")] {
            s.nodes.push(Node { overlay: true, ..node(raw, label, (100.0, 300.0, 100.0, 40.0), None) });
        }
        s.nodes.push(node("Alert", "", (100.0, 300.0, 100.0, 80.0), Some(0)));
        s.nodes.push(node("Button", "OK", (100.0, 340.0, 100.0, 40.0), Some(4)));
        let (title, buttons) = s.alert().unwrap();
        assert_eq!((title.as_str(), buttons), ("Allow Photos?", vec![3]));
    }
}
