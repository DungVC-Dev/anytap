//! The map of an app's screens: what earlier runs saw, so that the next flow is written right. The engines hand
//! over a trail of the trees and gestures of a run; `record` merges it into Library/Caches/anytap/map/<app>.json.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::options::{self, link, matching};
use crate::phone::Result;

static NOISE_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\d:.,%\s]*$").expect("a regex"));
static SCROLL_BAR_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(Vertical|Horizontal) scroll bar, \d+ pages?$").expect("a regex"));
const INTERACTIVE: [&str; 10] = ["Button", "Cell", "Switch", "RadioButton", "Tab", "Link", "TextField", "SecureTextField", "TextView", "Slider"];
const LABEL_LIMIT: usize = 40;
const NODES_PER_SCREEN: usize = 150;
const TITLE_BAND: f64 = 0.2;
const SCREEN_DAYS: i64 = 60;
const SCREENS_PER_APP: usize = 400;
const SCROLL_GESTURES: [&str; 2] = ["swipe", "scroll_to"];
const ENTRY_GESTURES: [&str; 2] = ["launch", "activate"];
const GESTURE_KEYS: [&str; 26] = [
    "label", "label_contains", "id", "element_type", "target", "anchor", "x", "y", "direction", "from", "to", "url", "hold", "edge",
    "at", "scale", "radians", "value", "index", "key", "count", "button", "modifiers", "taps", "dy", "spread",
];
const PATH_LIMIT: usize = 6;
/// What most pushed screens show: no proof of having arrived somewhere.
const SCREEN_CHROME: [&str; 9] = ["backbutton", "back", "chevron", "close", "cancel", "done", "edit", "more", "search"];
const INDEX_LABELS: usize = 8;

pub fn is_noise(label: &str) -> bool {
    NOISE_LABEL.is_match(label)
}

pub fn is_scroll_bar(label: &str) -> bool {
    SCROLL_BAR_LABEL.is_match(label)
}

fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map_or(&[], Vec::as_slice)
}

fn cut(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}

// MARK: - Screens

/// A trail's node has one `type`, a stored one a type per engine in `types`.
fn node_types(node: &Value) -> Vec<&str> {
    match node["types"].as_object() {
        Some(types) => types.values().filter_map(Value::as_str).collect(),
        None => vec![field(node, "type")],
    }
}

fn interactive(node: &Value) -> bool {
    node_types(node).iter().any(|t| INTERACTIVE.contains(t))
}

fn node_label(node: &Value) -> &str {
    let label = field(node, "label");
    if label.is_empty() { field(node, "label_contains") } else { label }
}

/// The nodes a flow can select, without values, noise and long text; interactive ones first.
fn normalized(nodes: &[Value]) -> Vec<Value> {
    let (mut first, mut other) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for node in nodes {
        let (mut label, id, kind) = (node_label(node).trim(), field(node, "id"), field(node, "type"));
        let known = INTERACTIVE.contains(&kind) || kind == "Heading" || kind == "StaticText";
        if id.is_empty() && !known {
            continue;
        }
        if is_noise(label) || is_scroll_bar(label) {
            label = "";
        }
        let long = label.chars().count() > LABEL_LIMIT;
        if (long && kind == "StaticText" && id.is_empty()) || (label.is_empty() && id.is_empty()) {
            continue;
        }
        let mut kept = Map::new();
        if long || (!label.is_empty() && field(node, "label").is_empty()) {
            kept.insert("label_contains".into(), json!(cut(label, LABEL_LIMIT)));
        } else if !label.is_empty() {
            kept.insert("label".into(), json!(label));
        }
        kept.insert("type".into(), json!(kind));
        if !id.is_empty() {
            kept.insert("id".into(), json!(id));
        }
        if seen.insert((cut(label, LABEL_LIMIT), id)) {
            if INTERACTIVE.contains(&kind) { &mut first } else { &mut other }.push(Value::Object(kept));
        }
    }
    first.append(&mut other);
    first.truncate(NODES_PER_SCREEN);
    first
}

fn frame(node: &Value) -> Option<[f64; 4]> {
    let f = &node["frame"];
    Some([f["x"].as_f64()?, f["y"].as_f64()?, f["width"].as_f64()?, f["height"].as_f64()?])
}

/// A Simulator's nodes as the app's name, the title and what is on screen.
fn simulator_screen(nodes: &[Value]) -> (String, String, Vec<Value>) {
    let root = nodes.iter().position(|n| n["type"] == "Application");
    let app = root.map(|r| field(&nodes[r], "AXLabel").to_owned()).unwrap_or_default();
    let Some([left, top, w, h]) = root.and_then(|r| frame(&nodes[r])) else { return (app, String::new(), Vec::new()) };
    let mut title: Option<(&str, f64)> = None;
    let mut kept = Vec::new();
    for (_, node) in nodes.iter().enumerate().filter(|(i, _)| Some(*i) != root) {
        let Some([x, y, width, height]) = frame(node) else { continue };
        let (cx, cy) = (x + width / 2.0, y + height / 2.0);
        if width <= 0.0 || height <= 0.0 || !(left..=left + w).contains(&cx) || !(top..=top + h).contains(&cy) {
            continue;
        }
        let (label, kind) = (field(node, "AXLabel").trim(), field(node, "type"));
        if kind == "Heading" && !label.is_empty() && y < top + h * TITLE_BAND && title.is_none_or(|(_, above)| y < above) {
            title = Some((label, y));
        }
        kept.push(json!({"label": label, "type": kind, "id": field(node, "AXUniqueId")}));
    }
    (app, title.map(|(t, _)| t.to_owned()).unwrap_or_default(), kept)
}

/// What tells a screen from others: its ids and interactive labels (else its text), and the ids alone. No types, on
/// which the engines do not agree.
struct Identity {
    all: HashSet<String>,
    ids: HashSet<String>,
}

fn identity(nodes: &[Value]) -> Identity {
    let (mut all, mut ids, mut texts) = (HashSet::new(), HashSet::new(), HashSet::new());
    for node in nodes {
        let (id, label) = (field(node, "id"), node_label(node));
        if !id.is_empty() {
            all.insert(format!("id:{id}"));
            ids.insert(format!("id:{id}"));
        }
        if label.is_empty() {
            continue;
        }
        if interactive(node) {
            all.insert(label.to_owned());
        } else if node_types(node).contains(&"StaticText") {
            texts.insert(label.to_owned());
        }
    }
    Identity { all: if all.is_empty() { texts } else { all }, ids }
}

/// How alike a stored screen and a seen one are, if they can be the same.
fn similarity(title: &str, seen: &Identity, stored_title: &str, stored: &Identity) -> Option<f64> {
    let (left, right, needed) = if !title.is_empty() && !stored_title.is_empty() {
        if title != stored_title {
            return None;
        }
        (&seen.all, &stored.all, 0.3)
    } else if seen.ids.len() >= 3 && stored.ids.len() >= 3 {
        (&seen.ids, &stored.ids, 0.5)
    } else {
        (&seen.all, &stored.all, 0.6)
    };
    let (small, large) = (left.len().min(right.len()) as f64, left.len().max(right.len()) as f64);
    // At best the ratio of the two sizes.
    if small == 0.0 || small / large < needed {
        return None;
    }
    let shared = left.intersection(right).count() as f64;
    let score = shared / (small + large - shared);
    (score >= needed).then_some(score)
}

/// The best stored screen for a seen one. `cache` has the identities of the stored ones.
fn best_match(screens: &Map<String, Value>, title: &str, nodes: &[Value], cache: &mut HashMap<String, Identity>) -> Option<String> {
    let seen = identity(nodes);
    let mut best: Option<(&String, f64)> = None;
    for (key, screen) in screens {
        let stored = cache.entry(key.clone()).or_insert_with(|| identity(list(screen, "nodes")));
        if let Some(score) = similarity(title, &seen, field(screen, "title"), stored)
            && best.is_none_or(|(_, b)| score > b)
        {
            best = Some((key, score));
        }
    }
    best.map(|(key, _)| key.clone())
}

/// What a step did, without typed text, launch arguments or timing.
fn kept_gesture(action: &Value) -> Value {
    let mut kept = Map::new();
    kept.insert("type".into(), action["type"].clone());
    for key in GESTURE_KEYS {
        if let Some(v) = action.get(key) {
            kept.insert(key.into(), v.clone());
        }
    }
    Value::Object(kept)
}

// MARK: - Trail

/// A Simulator run's trees and the gestures that worked, as `record` takes them. Only the latest tree counts: a
/// gesture starts from the one read just before the last touch of its action (`tap_nearest` reads again after its
/// tap, a prompt's tap comes before the real one); one read after that touch is where the gesture led.
pub struct Trail {
    bundle_id: String,
    app_label: Option<String>,
    capture_label: bool,
    latest: Option<Vec<Value>>,
    touched: bool,
    before: Option<Vec<Value>>,
    entries: Vec<Value>,
}

impl Trail {
    pub fn new(bundle_id: &str) -> Self {
        Self { bundle_id: bundle_id.into(), app_label: None, capture_label: true, latest: None, touched: false, before: None, entries: Vec::new() }
    }

    pub fn read(&mut self, nodes: &[Value]) {
        self.latest = Some(nodes.to_vec());
    }

    pub fn start_action(&mut self) {
        (self.touched, self.before) = (false, None);
    }

    pub fn touch(&mut self) {
        (self.touched, self.before) = (true, self.latest.take());
    }

    pub fn append(&mut self, nodes: &[Value]) {
        let (app, title, kept) = simulator_screen(nodes);
        if self.capture_label {
            (self.app_label, self.capture_label) = (Some(app.clone()), false);
        }
        let entry = if self.app_label.as_ref() != Some(&app) {
            json!({"break": true})
        } else {
            json!({"screen": {"app": self.bundle_id, "title": title, "nodes": kept}})
        };
        if self.entries.last() != Some(&entry) {
            self.entries.push(entry);
        }
    }

    pub fn gesture(&mut self, action: &Value) {
        let start = if self.touched { self.before.take() } else { self.latest.take() };
        let mut entry = json!({"gesture": kept_gesture(action)});
        match &start {
            Some(nodes) => self.append(nodes),
            None => entry["from"] = Value::Null,
        }
        self.entries.push(entry);
        self.start_action();
        let app = action["app"].as_str();
        if ENTRY_GESTURES.contains(&field(action, "type")) && app.is_none_or(|a| a == self.bundle_id) {
            self.capture_label = true;
        }
    }

    pub fn finish(&mut self) -> Vec<Value> {
        if let Some(nodes) = self.latest.take() {
            self.append(&nodes);
        }
        self.entries.clone()
    }
}

// MARK: - Merge

/// Seconds since 1970 as `2026-10-26T07:00:00Z`.
fn timestamp(seconds: i64) -> String {
    let (days, clock) = (seconds.div_euclid(86400), seconds.rem_euclid(86400));
    // Years from March, in eras of 400.
    let z = days + 719_468;
    let (era, day) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let m = (5 * day + 2) / 153;
    let (d, month) = (day - (153 * m + 2) / 5 + 1, if m < 10 { m + 3 } else { m - 9 });
    let year = year + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{d:02}T{:02}:{:02}:{:02}Z", clock / 3600, clock / 60 % 60, clock % 60)
}

fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn new_map(app: &str) -> Value {
    json!({"version": 1, "app": app, "updated": "", "next_key": 1, "screens": {}, "edges": []})
}

fn merge_nodes(stored: &mut Vec<Value>, nodes: &[Value], engine: &str) {
    for node in nodes {
        let same = |s: &&mut Value| node_label(s) == node_label(node) && field(s, "id") == field(node, "id");
        if let Some(known) = stored.iter_mut().find(same) {
            known["types"][engine] = node["type"].clone();
        } else if stored.len() < NODES_PER_SCREEN {
            let mut kept = Map::new();
            for (name, value) in node.as_object().into_iter().flatten().filter(|(n, _)| *n != "type") {
                kept.insert(name.clone(), value.clone());
            }
            kept.insert("types".into(), json!({engine: node["type"]}));
            stored.push(Value::Object(kept));
        }
    }
}

/// Counts a way from `origin`.
fn add_edge(edges: &mut Vec<Value>, origin: &str, action: Value, to: &str, now: &str) {
    if let Some(edge) = edges.iter_mut().find(|e| e["from"] == origin && e["gesture"] == action) {
        edge["to"] = json!(to);
        edge["last_seen"] = json!(now);
        edge["count"] = json!(edge["count"].as_u64().unwrap_or(0) + 1);
    } else {
        edges.push(json!({"from": origin, "gesture": action, "to": to, "last_seen": now, "count": 1}));
    }
}

/// Folds one run's trail into the map of `app`.
fn merge_trail(map: &mut Value, app: &str, trail: &[Value], engine: &str, now: &str) {
    let mut previous: Option<String> = None;
    let mut pending: Option<(Option<String>, Value)> = None;
    let mut entry_next = false;
    let mut cache = HashMap::new();
    for item in trail {
        if item.get("break").is_some() {
            (previous, pending) = (None, None);
        } else if let Some(gesture) = item.get("gesture") {
            let action = kept_gesture(gesture);
            entry_next = ENTRY_GESTURES.contains(&field(&action, "type"));
            pending = Some((previous.clone().filter(|_| item.get("from").is_none()), action));
        } else if let Some(seen) = item.get("screen") {
            let title = cut(field(seen, "title"), LABEL_LIMIT);
            let nodes = normalized(list(seen, "nodes"));
            if field(seen, "app") != app || identity(&nodes).all.is_empty() {
                (previous, pending) = (None, None);
                continue;
            }
            let way = pending.take().and_then(|(origin, action)| Some((origin?, action)));
            let next = map["next_key"].as_u64().unwrap_or(1);
            let Some(screens) = map["screens"].as_object_mut() else { return };
            let scrolled = way.as_ref().filter(|(o, a)| SCROLL_GESTURES.contains(&field(a, "type")) && field(&screens[o], "title") == title);
            let known = match scrolled {
                Some((origin, _)) => Some(origin.clone()),
                None => best_match(screens, &title, &nodes, &mut cache),
            };
            let fresh = known.is_none();
            let key = known.unwrap_or_else(|| format!("s{next}"));
            if fresh {
                screens.insert(key.clone(), json!({"title": title, "first_seen": now, "seen": 0, "nodes": []}));
            }
            let screen = &mut screens[&key];
            if let Some(stored) = screen["nodes"].as_array_mut() {
                merge_nodes(stored, &nodes, engine);
            }
            cache.remove(&key);
            if field(screen, "title").is_empty() {
                screen["title"] = json!(title);
            }
            screen["last_seen"] = json!(now);
            screen["seen"] = json!(screen["seen"].as_u64().unwrap_or(0) + 1);
            if entry_next {
                screen["entry"] = json!(true);
            }
            if fresh {
                map["next_key"] = json!(next + 1);
            }
            if let Some((origin, action)) = way.filter(|(o, _)| *o != key)
                && let Some(edges) = map["edges"].as_array_mut()
            {
                add_edge(edges, &origin, action, &key, now);
            }
            (previous, entry_next) = (Some(key), false);
        }
    }
}

/// Drops the screens not seen for 60 days, then the longest unseen ones beyond 400, with their edges.
fn prune(map: &mut Value, now: i64) {
    let cutoff = timestamp(now - SCREEN_DAYS * 86400);
    let Some(screens) = map["screens"].as_object_mut() else { return };
    screens.retain(|_, s| field(s, "last_seen") >= cutoff.as_str());
    if screens.len() > SCREENS_PER_APP {
        let mut recent: Vec<(String, String)> = screens.iter().map(|(k, s)| (field(s, "last_seen").to_owned(), k.clone())).collect();
        recent.sort_by(|a, b| b.0.cmp(&a.0));
        let recent: HashSet<String> = recent.into_iter().take(SCREENS_PER_APP).map(|(_, k)| k).collect();
        screens.retain(|k, _| recent.contains(k));
    }
    let left: HashSet<String> = screens.keys().cloned().collect();
    if let Some(edges) = map["edges"].as_array_mut() {
        edges.retain(|e| left.contains(field(e, "from")) && left.contains(field(e, "to")));
    }
}

pub fn map_dir() -> PathBuf {
    let own = std::env::var("FAST_UI_MAP_DIR").ok().filter(|v| !v.is_empty());
    own.map_or_else(|| crate::cli::home().join("Library/Caches/anytap/map"), |v| crate::cli::expanded(&v))
}

fn map_path(dir: &Path, app: &str) -> PathBuf {
    let safe: String = app.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    dir.join(format!("{safe}.json"))
}

/// `x.json` as `x.json<end>`.
fn beside(path: &Path, end: &str) -> PathBuf {
    PathBuf::from(format!("{}{end}", path.display()))
}

/// The map in `path`, if it is one.
fn parse_map(path: &Path) -> Option<Value> {
    let map: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let keys = ["version", "app", "updated", "next_key"];
    (keys.iter().all(|k| map.get(k).is_some()) && map["screens"].is_object() && map["edges"].is_array()).then_some(map)
}

fn locked(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new().append(true).create(true).open(beside(path, ".lock"))?;
    file.lock()?;
    Ok(file)
}

/// Merges a trail into the map of each app in it.
pub fn record(trail: &[Value], engine: &str) {
    if std::env::var("FAST_UI_MAP").as_deref() == Ok("0") {
        return;
    }
    if let Err(e) = record_in(&map_dir(), trail, engine, now()) {
        eprintln!("note: the screen map was not saved: {e}");
    }
}

fn record_in(dir: &Path, trail: &[Value], engine: &str, now: i64) -> std::io::Result<()> {
    let mut apps: Vec<&str> = trail.iter().map(|i| field(&i["screen"], "app")).filter(|a| !a.is_empty()).collect();
    apps.sort_unstable();
    apps.dedup();
    for app in apps {
        let path = map_path(dir, app);
        std::fs::create_dir_all(dir)?;
        let _lock = locked(&path)?;
        let mut map = match parse_map(&path) {
            Some(map) => map,
            None => {
                if path.exists() {
                    std::fs::rename(&path, beside(&path, ".bad"))?;
                }
                new_map(app)
            }
        };
        let stamp = timestamp(now);
        merge_trail(&mut map, app, trail, engine, &stamp);
        prune(&mut map, now);
        map["updated"] = json!(stamp);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let partial = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
        std::fs::write(&partial, format!("{map}\n"))?;
        std::fs::rename(&partial, &path)?;
    }
    Ok(())
}

// MARK: - Command

fn screens(map: &Value) -> impl Iterator<Item = (&String, &Value)> {
    map["screens"].as_object().into_iter().flatten()
}

/// The edges from an entry screen to each screen there is a way to, at most 6.
fn shortest_routes(map: &Value) -> HashMap<&str, Vec<&Value>> {
    let mut frontier: Vec<&str> = screens(map).filter(|(_, s)| s["entry"] == true).map(|(k, _)| k.as_str()).collect();
    let mut routes: HashMap<&str, Vec<&Value>> = frontier.iter().map(|k| (*k, Vec::new())).collect();
    while !frontier.is_empty() {
        let mut following = Vec::new();
        for origin in frontier {
            let route = routes[origin].clone();
            if route.len() >= PATH_LIMIT {
                continue;
            }
            for edge in list(map, "edges").iter().filter(|e| e["from"] == origin) {
                let to = field(edge, "to");
                if !routes.contains_key(to) {
                    routes.insert(to, [route.as_slice(), &[edge]].concat());
                    following.push(to);
                }
            }
        }
        frontier = following;
    }
    routes
}

fn labels(screen: &Value) -> impl Iterator<Item = &str> {
    list(screen, "nodes").iter().filter(|n| interactive(n)).map(node_label).filter(|l| !l.is_empty())
}

fn screen_name(map: &Value, key: &str) -> String {
    let screen = &map["screens"][key];
    let id = list(screen, "nodes").iter().map(|n| field(n, "id")).find(|i| !i.is_empty());
    let name = Some(field(screen, "title")).filter(|t| !t.is_empty()).or(id).or_else(|| labels(screen).next());
    format!("{key} \"{}\"", name.unwrap_or(key))
}

fn selector(node: &Value) -> Value {
    let key = ["id", "label", "label_contains"].into_iter().find(|k| !field(node, k).is_empty()).unwrap_or("label");
    json!({key: node[key]})
}

/// Something the target screen shows and the one before it does not, so that the check cannot pass before the step
/// has moved: the title, then a row or button, then an id, then any text.
fn expect_for(target: &Value, before: &Value) -> Option<Value> {
    let mut seen: HashSet<String> = HashSet::from([field(before, "title").to_lowercase()]);
    for node in list(before, "nodes") {
        seen.insert(node_label(node).to_lowercase());
        seen.insert(field(node, "id").to_lowercase());
    }
    let by_label = |node: &Value| {
        let key = if field(node, "label").is_empty() { "label_contains" } else { "label" };
        (key, node_label(node).to_owned())
    };
    let nodes = list(target, "nodes");
    let mut usable: Vec<(&str, String)> = vec![("label", field(target, "title").to_owned())];
    usable.extend(nodes.iter().filter(|n| interactive(n)).map(by_label));
    usable.extend(nodes.iter().map(|n| ("id", field(n, "id").to_owned())));
    usable.extend(nodes.iter().map(by_label));
    usable.retain(|(_, v)| !v.is_empty() && !seen.contains(&v.to_lowercase()) && !SCREEN_CHROME.contains(&v.to_lowercase().as_str()));
    // A version, a count or a date differs on the next iPhone.
    let plain = usable.iter().find(|(_, v)| !v.chars().any(char::is_numeric));
    plain.or(usable.first()).map(|(key, value)| json!({*key: value}))
}

/// A guarded request from an entry screen to the one with `text` as its title, else in a node.
fn path_to(app: &str, map: &Value, text: &str) -> String {
    let needle = text.to_lowercase();
    let node_of = |s: &Value| list(s, "nodes").iter().find(|n| has(n, &needle)).cloned();
    let titled: Vec<&str> = screens(map).filter(|(_, s)| field(s, "title").to_lowercase().contains(&needle)).map(|(k, _)| k.as_str()).collect();
    let by_title = !titled.is_empty();
    let candidates = if by_title { titled } else { screens(map).filter(|(_, s)| node_of(s).is_some()).map(|(k, _)| k.as_str()).collect() };
    let Some(first) = candidates.first() else { return format!("PATH none text={text}\n") };
    let routes = shortest_routes(map);
    let seen = |k: &str| field(&map["screens"][k], "last_seen").to_owned();
    let mut reachable: Vec<&str> = candidates.iter().copied().filter(|k| routes.contains_key(k)).collect();
    reachable.sort_by(|a, b| routes[a].len().cmp(&routes[b].len()).then_with(|| seen(b).cmp(&seen(a))));
    let Some(key) = reachable.first().copied() else {
        return format!("PATH none text={text} seen={} (no recorded way there)\n", screen_name(map, first));
    };
    let route = &routes[key];
    let start = route.first().map_or(key, |e| field(e, "from"));
    let select = node_of(&map["screens"][key]).filter(|_| !by_title).map(|n| format!(" select={}", selector(&n))).unwrap_or_default();
    let request: Vec<Value> = route
        .iter()
        .map(|edge| {
            let mut step = edge["gesture"].clone();
            let screen = |end: &str| &map["screens"][field(edge, end)];
            if let Some(expected) = expect_for(screen("to"), screen("from")) {
                step["expect"] = expected;
            }
            step
        })
        .collect();
    let (to, from) = (screen_name(map, key), screen_name(map, start));
    format!("PATH app={app} to={to} from={from} steps={}{select}\n{}\n", route.len(), json!(request))
}

/// `needle`, in lower case, is in the node's label or id.
fn has(node: &Value, needle: &str) -> bool {
    node_label(node).to_lowercase().contains(needle) || field(node, "id").to_lowercase().contains(needle)
}

fn path_text(routes: &HashMap<&str, Vec<&Value>>, key: &str) -> String {
    match routes.get(key) {
        None => "unknown".into(),
        Some(route) if route.is_empty() => "entry".into(),
        Some(route) => json!(route.iter().map(|e| &e["gesture"]).collect::<Vec<_>>()).to_string(),
    }
}

fn types_text(node: &Value) -> String {
    let types = node["types"].as_object().into_iter().flatten();
    types.map(|(engine, kind)| format!("{engine}:{}", kind.as_str().unwrap_or_default())).collect::<Vec<_>>().join(",")
}

fn list_maps(dir: &Path) -> String {
    let maps = matching(dir, "", ".json");
    if maps.is_empty() {
        return format!("MAP none dir={}\n", link(dir));
    }
    let line = |path: &PathBuf| {
        let Some(map) = parse_map(path) else {
            return format!("MAP bad app={} path={}\n", path.file_stem().unwrap_or_default().display(), link(path));
        };
        let size = std::fs::metadata(path).map_or(0, |m| m.len()) as f64 / 1024.0;
        let size = size.round_ties_even().max(1.0);
        let (app, updated) = (field(&map, "app"), cut(field(&map, "updated"), 10));
        format!("MAP app={app} screens={} size={size}K updated={updated} path={}\n", screens(&map).count(), link(path))
    };
    maps.iter().map(line).collect()
}

/// What to print, and the exit code.
fn show_map(dir: &Path, app: &str, find: Option<&str>, key: Option<&str>, to: Option<&str>) -> (i32, String) {
    let path = map_path(dir, app);
    if !path.exists() {
        return (0, format!("MAP none app={app}\n"));
    }
    let Some(map) = parse_map(&path) else { return (1, format!("MAP bad app={app} path={}\n", link(&path))) };
    if let Some(text) = to {
        return (0, path_to(app, &map, text));
    }
    let routes = shortest_routes(&map);
    let about = |key: &str, s: &Value| format!("{} seen={} last={}", screen_name(&map, key), s["seen"], cut(field(s, "last_seen"), 10));
    if let Some(key) = key.filter(|k| !k.is_empty()) {
        let Some(screen) = map["screens"].get(key) else { return (1, format!("SCREEN none key={key} app={app}\n")) };
        let mut out = format!("SCREEN {} path={}\n", about(key, screen), path_text(&routes, key));
        for node in list(screen, "nodes") {
            let words = ["label", "label_contains", "id"].into_iter().filter(|k| !field(node, k).is_empty());
            let words: String = words.map(|k| format!("{k}={} ", field(node, k))).collect();
            out.push_str(&format!("{words}types={}\n", types_text(node)));
        }
        return (0, out);
    }
    let mut out = String::new();
    if let Some(text) = find {
        let needle = text.to_lowercase();
        for (key, screen) in screens(&map) {
            for node in list(screen, "nodes").iter().filter(|n| has(n, &needle)) {
                let (name, path) = (screen_name(&map, key), path_text(&routes, key));
                out.push_str(&format!("{name} select={} types={} path={path}\n", selector(node), types_text(node)));
            }
        }
        return (0, if out.is_empty() { format!("FIND none text={text}\n") } else { out });
    }
    let (count, edges, updated) = (screens(&map).count(), list(&map, "edges").len(), cut(field(&map, "updated"), 10));
    out.push_str(&format!("MAP app={app} screens={count} edges={edges} updated={updated} path={}\n", link(&path)));
    for (key, screen) in screens(&map) {
        let labels: Vec<&str> = labels(screen).take(INDEX_LABELS).collect();
        out.push_str(&format!("{} labels={} path={}\n", about(key, screen), json!(labels), path_text(&routes, key)));
    }
    (0, out)
}

/// Deletes a map and its `.bad` copy. The lock stays: a run holding it would write while the next locks a new file.
fn clear_map(path: &Path) -> Result<()> {
    let _lock = locked(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for file in [path, &beside(path, ".bad")] {
        if file.exists() {
            std::fs::remove_file(file).map_err(|e| format!("{}: {e}", file.display()))?;
        }
    }
    Ok(())
}

fn clear(dir: &Path, target: &str) -> Result<String> {
    if target == "--all" {
        let maps = matching(dir, "", ".json");
        maps.iter().try_for_each(|m| clear_map(m))?;
        for bad in matching(dir, "", ".json.bad") {
            let _ = std::fs::remove_file(bad);
        }
        return Ok(format!("CLEARED apps={}\n", maps.len()));
    }
    if dir.is_dir() {
        clear_map(&map_path(dir, target))?;
    }
    Ok(format!("CLEARED app={target}\n"))
}

const HELP: &str = "usage: anytap map [-h] [--find FIND] [--screen SCREEN] [--path-to PATH_TO] [app]

Print what earlier anytap simulator / anytap runner runs saw of an app
(~/Library/Caches/anytap/map). `anytap map clear <bundle id>|--all` deletes maps.

positional arguments:
  app                Bundle id; without it, list every map

options:
  -h, --help         show this help message and exit
  --find FIND        Nodes whose label or id contains this text, with a selector and the path
  --screen SCREEN    Every node of one screen key (s12)
  --path-to PATH_TO  A guarded do request (each step with an expect) from an entry screen to the
                     screen titled with this text, else the one showing it";

pub fn main(args: &[String]) -> Result<i32> {
    let dir = map_dir();
    if args.first().is_some_and(|a| a == "clear") {
        let [_, target] = args else {
            eprintln!("usage: anytap map clear <bundle id> | --all");
            return Ok(2);
        };
        print!("{}", clear(&dir, target)?);
        return Ok(0);
    }
    let o = match options::parse(HELP, args, &["--find", "--screen", "--path-to"], &[], 1) {
        Ok(o) => o,
        Err(code) => return Ok(code),
    };
    let (code, out) = match o.words.first().filter(|w| !w.is_empty()) {
        Some(app) => show_map(&dir, app, o.get("--find"), o.get("--screen"), o.get("--path-to")),
        None => (0, list_maps(&dir)),
    };
    print!("{out}");
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Scratch;

    const APP: &str = "com.example.app";
    const NOW: i64 = 1_792_998_000;

    fn buttons(labels: &[&str]) -> Vec<Value> {
        labels.iter().map(|l| json!({"label": l, "type": "Button"})).collect()
    }

    fn texts(labels: &[&str]) -> Vec<Value> {
        labels.iter().map(|l| json!({"label": l, "type": "StaticText"})).collect()
    }

    fn screen(title: &str, labels: &[&str]) -> Value {
        json!({"screen": {"app": APP, "title": title, "nodes": buttons(labels)}})
    }

    fn settings() -> Value {
        screen("Settings", &["General", "Privacy", "Wi-Fi"])
    }

    fn general() -> Value {
        screen("General", &["About", "Software Update", "Storage"])
    }

    fn tap(label: &str) -> Value {
        json!({"gesture": {"type": "tap_label", "label": label}})
    }

    fn launch() -> Value {
        json!({"gesture": {"type": "launch"}})
    }

    fn merged_into(mut map: Value, trail: &[Value]) -> Value {
        merge_trail(&mut map, APP, trail, "simulator", &timestamp(NOW));
        map
    }

    fn merged(trail: &[Value]) -> Value {
        merged_into(new_map(APP), trail)
    }

    fn keys(map: &Value) -> Vec<&String> {
        screens(map).map(|(k, _)| k).collect()
    }

    #[test]
    fn times_are_utc() {
        assert_eq!(timestamp(NOW), "2026-10-26T07:00:00Z");
        assert_eq!(timestamp(951_782_399 + 1), "2000-02-29T00:00:00Z");
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn noise_and_decoration_are_dropped() {
        assert!(is_noise("12:41") && is_noise("") && !is_noise("a1"));
        assert!(is_scroll_bar("Vertical scroll bar, 2 pages") && !is_scroll_bar("scroll bar"));
        let raw = [
            json!({"label": "12:41", "type": "StaticText"}),
            json!({"label": "Vertical scroll bar, 2 pages", "type": "Other"}),
            json!({"label": "q", "type": "Other"}),
            json!({"type": "Image"}),
            json!({"label": "x".repeat(41), "type": "StaticText"}),
            json!({"label": "General", "type": "Cell", "id": ""}),
            json!({"type": "Other", "id": "close"}),
        ];
        assert_eq!(normalized(&raw), [json!({"label": "General", "type": "Cell"}), json!({"type": "Other", "id": "close"})]);
        let long = "Reply to the message about tomorrow's meeting at the office";
        let kept = json!({"label_contains": &long[..40], "type": "Button"});
        assert_eq!(normalized(&[json!({"label": long, "type": "Button"})]), [kept.clone()]);
        assert_eq!(normalized(&[json!({"label_contains": &long[..40], "type": "Button", "id": ""})]), [kept]);
    }

    #[test]
    fn nodes_are_capped_interactive_first() {
        let names: Vec<String> = (0..210).map(|i| format!("N{i} x")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let kept = normalized(&[texts(&names[..200]), buttons(&names[200..])].concat());
        assert_eq!((kept.len(), &kept[9]["type"], &kept[10]["type"]), (150, &json!("Button"), &json!("StaticText")));
    }

    #[test]
    fn a_simulator_screen_has_a_title_and_what_is_on_it() {
        let ax = |label: &str, kind: &str, x: i32, y: i32, w: i32, h: i32| json!({"AXLabel": label, "type": kind, "frame": {"x": x, "y": y, "width": w, "height": h}});
        let raw = [
            ax("Settings", "Application", 0, 0, 400, 800),
            ax("General", "Heading", 150, 40, 100, 20),
            ax("About", "Heading", 16, 300, 100, 20),
            ax("Off", "Button", 500, 300, 100, 40),
            ax("About", "Button", 10, 340, 100, 40),
        ];
        let (app, title, kept) = simulator_screen(&raw);
        assert_eq!((app.as_str(), title.as_str(), kept.len()), ("Settings", "General", 3));
        assert_eq!(kept[2], json!({"label": "About", "type": "Button", "id": ""}));
    }

    #[test]
    fn screens_match_by_title_ids_or_labels() {
        let matched = |stored: &[Value], title: &str, seen: &str, nodes: &[Value]| {
            let screens = json!({"s1": {"title": title, "nodes": stored}});
            best_match(screens.as_object().unwrap(), seen, nodes, &mut HashMap::new()).is_some()
        };
        let abc = buttons(&["A", "B", "C"]);
        assert!(matched(&abc, "General", "General", &buttons(&["A", "B", "X", "Y"])));
        assert!(!matched(&abc, "General", "About", &abc));
        let seven = buttons(&["A", "B", "C", "D", "E", "F", "G"]);
        assert!(!matched(&seven, "", "", &buttons(&["A", "B", "C", "D", "X", "Y"])));
        assert!(matched(&seven, "", "", &buttons(&["A", "B", "C", "D", "E", "F", "X"])));
        let data = |ids: &[&str], names: &[&str]| [ids.iter().map(|i| json!({"id": i, "type": "Button"})).collect(), buttons(names)].concat();
        assert!(matched(&data(&["w", "s", "f", "m"], &["Ann", "Bob"]), "", "", &data(&["w", "s", "f", "e"], &["Cid", "Dee"])));
        assert_eq!(identity(&texts(&["Hello"])).all, HashSet::from(["Hello".to_owned()]));
    }

    #[test]
    fn a_gesture_keeps_no_text_and_one_order() {
        assert_eq!(kept_gesture(&json!({"type": "type_text", "text": "secret"})).to_string(), r#"{"type":"type_text"}"#);
        let tap = json!({"label": "General", "timeout": 6, "type": "tap_label"});
        assert_eq!(kept_gesture(&tap).to_string(), r#"{"type":"tap_label","label":"General"}"#);
        let drag = json!({"type": "two_finger_drag", "dy": -0.25, "spread": 80, "element_type": "Map"});
        assert_eq!(kept_gesture(&drag), drag);
    }

    #[test]
    fn a_trail_becomes_screens_and_edges() {
        let map = merged(&[launch(), settings(), tap("General"), general()]);
        assert_eq!(keys(&map), ["s1", "s2"]);
        assert_eq!((&map["screens"]["s1"]["entry"], &map["screens"]["s2"]["entry"]), (&json!(true), &Value::Null));
        assert_eq!(map["screens"]["s2"]["nodes"][0], json!({"label": "About", "types": {"simulator": "Button"}}));
        let edge = &map["edges"][0];
        assert_eq!((&edge["from"], &edge["to"], &edge["count"]), (&json!("s1"), &json!("s2"), &json!(1)));
        let map = merged_into(map, &[settings(), tap("General"), screen("Sign In", &["Email", "Password"])]);
        assert_eq!(list(&map, "edges").len(), 1);
        assert_eq!((&map["edges"][0]["to"], &map["edges"][0]["count"], &map["screens"]["s1"]["seen"]), (&json!("s3"), &json!(2), &json!(2)));
    }

    #[test]
    fn what_hides_the_way_makes_no_edge() {
        let elsewhere = json!({"screen": {"app": "com.example.home", "title": "", "nodes": buttons(&["Safari"])}});
        let blind = json!({"gesture": {"type": "tap_point", "x": 1}, "from": null});
        let empty = json!({"screen": {"app": APP, "title": "", "nodes": []}});
        for between in [vec![blind], vec![tap("General"), json!({"break": true})], vec![tap("General"), elsewhere, tap("x")], vec![tap("x"), empty]] {
            let map = merged(&[vec![settings()], between, vec![general()]].concat());
            assert_eq!((keys(&map).len(), list(&map, "edges").len()), (2, 0));
        }
        let swipe = json!({"gesture": {"type": "swipe", "direction": "up"}});
        let map = merged(&[screen("S", &["A", "B", "C"]), swipe, screen("S", &["D", "E", "F"])]);
        assert_eq!((keys(&map).len(), list(&map["screens"]["s1"], "nodes").len()), (1, 6));
        let title = "Dinner plans with the whole family next Saturday evening at home";
        let map = merged(&[screen(title, &["Reply", "Call"]), screen(title, &["Reply", "Video"])]);
        assert_eq!((keys(&map).len(), field(&map["screens"]["s1"], "title")), (1, &title[..40]));
    }

    #[test]
    fn old_screens_go_with_their_edges() {
        let mut map = merged(&[settings(), tap("General"), general()]);
        map["screens"]["s1"]["last_seen"] = json!(timestamp(NOW - 61 * 86400));
        prune(&mut map, NOW);
        assert_eq!((keys(&map), list(&map, "edges").len()), (vec![&"s2".to_owned()], 0));
        let mut map = new_map(APP);
        for i in 0..405 {
            map["screens"][format!("s{i}")] = json!({"nodes": [], "last_seen": timestamp(NOW - i * 60)});
        }
        prune(&mut map, NOW);
        assert_eq!(keys(&map).len(), 400);
        assert!(map["screens"].get("s404").is_none() && map["screens"].get("s399").is_some());
    }

    #[test]
    fn a_run_leaves_a_trail() {
        let tree = |app: &str, title: &str| {
            let bounds = json!({"x": 0, "y": 0, "width": 400, "height": 800});
            let at = json!({"x": 0, "y": 10, "width": 400, "height": 20});
            vec![json!({"AXLabel": app, "type": "Application", "frame": bounds}), json!({"AXLabel": title, "type": "Heading", "frame": at})]
        };
        let mut trail = Trail::new(APP);
        trail.read(&tree("App", "One"));
        trail.touch();
        trail.read(&tree("App", "Two"));
        trail.gesture(&json!({"type": "tap_nearest", "timeout": 3}));
        trail.gesture(&json!({"type": "swipe"}));
        trail.gesture(&json!({"type": "wait"}));
        trail.read(&tree("Other", "Three"));
        let said: Vec<String> = trail.finish().iter().map(|e| format!("{}{}", field(&e["screen"], "title"), e["gesture"]["type"])).collect();
        assert_eq!(said, ["Onenull", "\"tap_nearest\"", "Twonull", "\"swipe\"", "\"wait\"", "null"]);
        let entries = trail.finish();
        assert_eq!((entries[4].get("from"), entries[5].get("break")), (Some(&Value::Null), Some(&json!(true))));
    }

    #[test]
    fn a_bad_map_is_kept_aside() {
        let dir = Scratch::new(&std::env::temp_dir(), "anytap-map").unwrap();
        let path = map_path(&dir.0, APP);
        std::fs::write(&path, r#"{"screens": {}, "edges": []}"#).unwrap();
        assert!(list_maps(&dir.0).starts_with(&format!("MAP bad app={APP} path=file://")));
        assert_eq!(show_map(&dir.0, APP, None, None, None).0, 1);
        record_in(&dir.0, &[settings()], "device", NOW).unwrap();
        assert!(beside(&path, ".bad").exists() && parse_map(&path).is_some());
        assert_eq!(clear(&dir.0, APP).unwrap(), format!("CLEARED app={APP}\n"));
        assert_eq!(matching(&dir.0, "", ""), [beside(&path, ".lock")]);
        assert_eq!(clear(&dir.0, "--all").unwrap(), "CLEARED apps=0\n");
    }

    #[test]
    fn two_runs_at_once_both_count() {
        let dir = Scratch::new(&std::env::temp_dir(), "anytap-map").unwrap();
        std::thread::scope(|s| {
            for title in ["One", "Two"] {
                let dir = &dir.0;
                s.spawn(move || record_in(dir, &[screen(title, &[title])], "simulator", NOW).unwrap());
            }
        });
        assert_eq!(keys(&parse_map(&map_path(&dir.0, APP)).unwrap()).len(), 2);
    }

    #[test]
    fn the_command_prints_the_map() {
        let dir = Scratch::new(&std::env::temp_dir(), "anytap-map").unwrap();
        assert!(list_maps(&dir.0).starts_with("MAP none dir=file:///"));
        let about = screen("About", &["Name", "Model Name"]);
        let trail = [launch(), settings(), tap("General"), general(), tap("About"), about, json!({"break": true}), screen("Orphan", &["Lonely"])];
        record_in(&dir.0, &trail, "simulator", NOW).unwrap();
        let show = |find, key, to| show_map(&dir.0, APP, find, key, to);
        let out = show(None, None, None).1;
        assert!(out.starts_with(&format!("MAP app={APP} screens=4 edges=2 updated=2026-10-26 path=file://")), "{out}");
        assert!(out.contains("s1 \"Settings\" seen=1 last=2026-10-26 labels=[\"General\",\"Privacy\",\"Wi-Fi\"] path=entry\n"), "{out}");
        assert!(out.contains("path=[{\"type\":\"tap_label\",\"label\":\"General\"},{\"type\":\"tap_label\",\"label\":\"About\"}]\n"), "{out}");
        assert!(out.contains("s4 \"Orphan\" seen=1 last=2026-10-26 labels=[\"Lonely\"] path=unknown\n"), "{out}");
        assert_eq!(show(Some("abou"), None, None).1.lines().next().unwrap(),
            "s2 \"General\" select={\"label\":\"About\"} types=simulator:Button path=[{\"type\":\"tap_label\",\"label\":\"General\"}]");
        assert_eq!(show(Some("nothing"), None, None), (0, "FIND none text=nothing\n".into()));
        assert!(show(None, Some("s2"), None).1.contains("\nlabel=Software Update types=simulator:Button\n"));
        assert_eq!(show(None, Some("s9"), None).0, 1);
        assert_eq!(show(None, None, Some("storage")).1, "PATH app=com.example.app to=s2 \"General\" from=s1 \"Settings\" steps=1 \
            select={\"label\":\"Storage\"}\n[{\"type\":\"tap_label\",\"label\":\"General\",\"expect\":{\"label\":\"About\"}}]\n");
        assert!(show(None, None, Some("settings")).1.starts_with("PATH app=com.example.app to=s1 \"Settings\" from=s1 \"Settings\" steps=0\n"));
        assert_eq!(show(None, None, Some("lonely")).1, "PATH none text=lonely seen=s4 \"Orphan\" (no recorded way there)\n");
        assert_eq!(show(None, None, Some("nowhere")).1, "PATH none text=nowhere\n");
        assert_eq!(show_map(&dir.0, "com.example.none", None, None, None), (0, "MAP none app=com.example.none\n".into()));
    }

    #[test]
    fn a_check_names_what_only_the_target_shows() {
        let node = |id: &str, label: &str| json!({"id": id, "label": label, "types": {"device": "Button"}});
        let before = json!({"title": "Settings", "nodes": [node("", "General")]});
        let target = json!({"title": "General", "nodes": [node("BackButton", "Settings"), node("", "chevron"), node("A", "iOS 26.5"), node("A", "About")]});
        assert_eq!(expect_for(&target, &before), Some(json!({"label": "About"})));
        assert_eq!(expect_for(&before, &before), None);
    }
}
