//! `anytap amplitude`: what an app tracks against its tracking plan. Every command prints one summary line and
//! the rows that are wrong, so that an agent never reads the workbook or a log.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::phone::Result;

const USAGE: &str = "usage: anytap amplitude plan <plan.xlsx> [--sheet <name>] [--out events.json]
       anytap amplitude code <events.json> <source folder> [--out static.json]
       anytap amplitude key <built .app> --project <folder> [--key-name AMPLITUDE_API_KEY]
       anytap amplitude match <events.json|-> <run folder, log or .har>… [--expect <expect.json>] [--line <regex>] [--who <user or device id>] [--out report.md]";
const HEADERS: [(&str, &str); 6] = [
    ("category", "category"),
    ("event name (display)", "name"),
    ("ingested name", "ingested"),
    ("source", "source"),
    ("trigger description", "trigger"),
    ("event properties", "properties"),
];
/// Added after the app prints the line (by SDK plugins): only Amplitude can prove them.
const ENRICHED: [&str; 2] = ["app theme", "from background"];
const LINE: &str = r"\[TRACKING\]\[Amplitude\] event=(?P<event>.+?) params=(?P<params>[\[{].*[\]}])";

macro_rules! regex {
    ($name:ident, $text:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).expect("a regex"));
    };
}
regex!(NUMBERED, r"^\s*\d+[.)]\s*");
regex!(NOTE, r"\s*[(:]|\s+[-–]");
regex!(CASE, r"^\s*case\s+(?:let\s+)?(.+?):\s*(.*)$");
regex!(NAME, r"\.(\w+)");
regex!(KEY, r#""([^"\n]{1,60})"\s*:"#);
regex!(RETURNED, r#"return\s+"([^"]+)""#);
regex!(PAIR, r#""((?:[^"\\]|\\.)*)":\s*("(?:[^"\\]|\\.)*"|[^,\]]+)"#);

pub fn run(args: &[String]) -> Result<i32> {
    let mut words = Vec::new();
    let mut options: HashMap<&str, &str> = HashMap::new();
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        match a.strip_prefix("--") {
            Some(name @ ("sheet" | "out" | "project" | "key-name" | "expect" | "line" | "who")) => {
                options.insert(name, rest.next().ok_or(format!("{a} needs a value"))?);
            }
            Some(_) => return Err(USAGE.into()),
            None => words.push(a.as_str()),
        }
    }
    let out = |default: &str| PathBuf::from(options.get("out").copied().unwrap_or(default));
    match words.as_slice() {
        ["plan", book] => plan(Path::new(book), options.get("sheet").copied(), &out("events.json")),
        ["code", events, source] => code(Path::new(events), Path::new(source), &out("static.json")),
        ["key", app] => {
            let project = options.get("project").ok_or("--project is missing")?;
            key(Path::new(app), Path::new(project), options.get("key-name").copied().unwrap_or("AMPLITUDE_API_KEY"))
        }
        ["match", events, logs @ ..] if !logs.is_empty() => {
            let line = options.get("line").copied().unwrap_or(LINE);
            compare(events, logs, options.get("expect").copied(), line, options.get("who").copied(), &out("tracking-report.md"))
        }
        _ => Err(USAGE.into()),
    }
}

fn read(path: &Path) -> Result<String> {
    std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_json(path: &Path) -> Result<Value> {
    serde_json::from_str(&read(path)?).map_err(|e| format!("{} is not JSON: {e}", path.display()))
}

fn write(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The files under `root` with one of these extensions; not hidden folders or links.
fn files(root: &Path, extensions: &[&str], found: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let hidden = p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if hidden || p.is_symlink() {
            continue;
        }
        if p.is_dir() {
            files(&p, extensions, found);
        } else if p.extension().is_some_and(|e| extensions.iter().any(|x| e == *x)) {
            found.push(p);
        }
    }
}

// MARK: - plan

#[derive(Clone, Default)]
struct Cell {
    text: String,
    struck: bool,
}

struct Workbook(zip::ZipArchive<std::fs::File>);

impl Workbook {
    fn part(&mut self, name: &str) -> Result<String> {
        let mut text = String::new();
        self.0
            .by_name(name)
            .map_err(|e| format!("{name}: {e}"))?
            .take(200 << 20)
            .read_to_string(&mut text)
            .map_err(|e| format!("{name}: {e}"))?;
        Ok(text)
    }
}

fn parse(text: &str) -> Result<roxmltree::Document<'_>> {
    roxmltree::Document::parse(text).map_err(|e| format!("the workbook is broken: {e}"))
}

fn named<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = roxmltree::Node<'a, 'i>> {
    n.descendants().filter(move |d| d.tag_name().name() == name)
}

/// A text with its formatting runs joined, without reading aids.
fn joined(n: roxmltree::Node) -> String {
    named(n, "t")
        .filter(|t| t.parent().is_none_or(|p| p.tag_name().name() != "rPh"))
        .filter_map(|t| t.text())
        .collect()
}

fn column(reference: &str) -> Option<usize> {
    let letters = reference.bytes().take_while(u8::is_ascii_uppercase);
    letters.fold(None, |n, b| Some(n.unwrap_or(0) * 26 + usize::from(b - b'A') + 1)).map(|n| n - 1).filter(|n| *n < 16_384)
}

/// Every sheet's name and rows.
fn sheets(path: &Path) -> Result<Vec<(String, Vec<Vec<Cell>>)>> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut book = Workbook(zip::ZipArchive::new(file).map_err(|e| format!("{} is not an xlsx workbook: {e}", path.display()))?);
    let strings: Vec<String> = match book.part("xl/sharedStrings.xml") {
        Ok(text) => named(parse(&text)?.root(), "si").map(joined).collect(),
        Err(_) => Vec::new(),
    };
    let struck: Vec<bool> = match book.part("xl/styles.xml") {
        Ok(text) => {
            let doc = parse(&text)?;
            let fonts: Vec<bool> = named(doc.root(), "fonts")
                .flat_map(|f| f.children().filter(|c| c.tag_name().name() == "font"))
                .map(|f| named(f, "strike").any(|s| !matches!(s.attribute("val"), Some("0" | "false"))))
                .collect();
            named(doc.root(), "cellXfs")
                .flat_map(|x| x.children().filter(|c| c.tag_name().name() == "xf"))
                .map(|x| x.attribute("fontId").and_then(|i| i.parse::<usize>().ok()).and_then(|i| fonts.get(i).copied()).unwrap_or(false))
                .collect()
        }
        Err(_) => Vec::new(),
    };
    let links = book.part("xl/_rels/workbook.xml.rels")?;
    let links: HashMap<String, String> = named(parse(&links)?.root(), "Relationship")
        .filter_map(|r| Some((r.attribute("Id")?.to_owned(), r.attribute("Target")?.to_owned())))
        .collect();
    let index = book.part("xl/workbook.xml")?;
    let mut found = Vec::new();
    for sheet in named(parse(&index)?.root(), "sheet") {
        let id = sheet.attributes().find(|a| a.name() == "id" && a.namespace().is_some()).map(|a| a.value());
        let Some(target) = id.and_then(|i| links.get(i)) else { continue };
        let target = target.strip_prefix('/').map_or_else(|| format!("xl/{target}"), str::to_owned);
        let Ok(text) = book.part(&target) else { continue };
        let mut rows = Vec::new();
        for row in named(parse(&text)?.root(), "row") {
            let mut cells: Vec<Cell> = Vec::new();
            for c in row.children().filter(|c| c.tag_name().name() == "c") {
                let at = c.attribute("r").and_then(column).unwrap_or(cells.len());
                let v = c.children().find(|v| v.tag_name().name() == "v").and_then(|v| v.text()).unwrap_or_default();
                let text = match c.attribute("t") {
                    Some("s") => v.parse::<usize>().ok().and_then(|i| strings.get(i).cloned()).unwrap_or_default(),
                    Some("inlineStr") => joined(c),
                    _ => v.to_owned(),
                };
                let style = c.attribute("s").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
                if cells.len() <= at {
                    cells.resize(at + 1, Cell::default());
                }
                cells[at] = Cell { text, struck: struck.get(style).copied().unwrap_or(false) };
            }
            rows.push(cells);
        }
        found.push((sheet.attribute("name").unwrap_or_default().to_owned(), rows));
    }
    Ok(found)
}

fn source_kind(source: &str) -> &'static str {
    let source = source.to_lowercase();
    if source.contains("backend") || source.contains("http api") {
        "backend"
    } else if source.contains("amplitude sdk") {
        "sdk"
    } else {
        "client"
    }
}

/// "1. name (note)", "name: note" and "name - note" give "name"; "sign-in method" stays whole.
fn property_names(cell: &str) -> Vec<String> {
    cell.lines()
        .map(|l| NUMBERED.replace(l, "").trim().to_owned())
        .map(|l| NOTE.splitn(&l, 2).next().unwrap_or_default().trim().to_owned())
        .filter(|l| !l.is_empty() && l.chars().count() < 60)
        .collect()
}

fn columns(rows: &[Vec<Cell>]) -> HashMap<&'static str, usize> {
    let mut found = HashMap::new();
    for (i, cell) in rows.first().into_iter().flatten().enumerate() {
        let title = cell.text.trim().to_lowercase();
        if let Some((_, key)) = HEADERS.iter().find(|(t, _)| *t == title) {
            found.insert(*key, i);
        }
    }
    found
}

fn events(rows: &[Vec<Cell>]) -> Vec<Value> {
    let columns = columns(rows);
    let mut found = Vec::new();
    for row in rows.iter().skip(1) {
        let cell = |key: &str| columns.get(key).and_then(|i| row.get(*i)).cloned().unwrap_or_default();
        let name = cell("name");
        if name.text.trim().is_empty() || name.struck || cell("ingested").text.trim().is_empty() {
            continue;
        }
        let trigger: String = cell("trigger").text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
        found.push(json!({
            "name": name.text.trim(), "category": cell("category").text.trim(), "kind": source_kind(&cell("source").text),
            "trigger": trigger, "properties": property_names(&cell("properties").text),
        }));
    }
    found
}

fn plan(path: &Path, wanted: Option<&str>, out: &Path) -> Result<i32> {
    let all = sheets(path)?;
    // A plan's sheet is the one with its columns, whatever it is called.
    let sheet = all.iter().find(|(name, rows)| match wanted {
        Some(w) => name == w,
        None => ["name", "ingested"].iter().all(|k| columns(rows).contains_key(k)),
    });
    let Some((name, rows)) = sheet else {
        let names: Vec<&str> = all.iter().map(|(n, _)| n.as_str()).collect();
        return Err(format!(
            "no sheet {}; the workbook has {names:?}",
            wanted.map_or("with the columns 'Event Name (display)' and 'Ingested name'".to_owned(), |w| format!("'{w}'"))
        ));
    };
    let events = events(rows);
    let of = |kind: &str| events.iter().filter(|e| e["kind"] == kind).count();
    let properties: usize = events.iter().filter_map(|e| e["properties"].as_array()).map(Vec::len).sum();
    write(out, &format!("{:#}\n", json!(events)))?;
    println!(
        "PLAN sheet={name:?} events={} client={} sdk={} backend={} properties={properties} out={}",
        events.len(), of("client"), of("sdk"), of("backend"), out.display()
    );
    Ok(0)
}

// MARK: - code

/// The body of `var <name>`'s braces.
fn body<'a>(text: &'a str, name: &str) -> &'a str {
    let Some(start) = text.find(&format!("var {name}")) else { return "" };
    let text = &text[start..];
    let mut depth = 0;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth <= 0 {
                    return &text[..i];
                }
            }
            _ => {}
        }
    }
    text
}

/// Each `case` of a switch: the names it lists, and its lines.
fn cases(body: &str) -> Vec<(Vec<String>, String)> {
    let mut found: Vec<(Vec<String>, String)> = Vec::new();
    for line in body.lines() {
        if let Some(m) = CASE.captures(line) {
            found.push((NAME.captures_iter(&m[1]).map(|n| n[1].to_owned()).collect(), m[2].to_owned()));
        } else if let Some((_, rest)) = found.last_mut() {
            rest.push('\n');
            rest.push_str(line);
        }
    }
    found
}

/// The events a Swift file's `eventName` and `parameters` switches name, with their keys.
fn swift_events(text: &str) -> Vec<(String, BTreeSet<String>)> {
    let mut keys: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (names, rest) in cases(body(text, "parameters")) {
        for n in names {
            keys.entry(n).or_default().extend(KEY.captures_iter(&rest).map(|k| k[1].to_owned()));
        }
    }
    let mut found = Vec::new();
    for (names, rest) in cases(body(text, "eventName")) {
        if let Some(m) = RETURNED.captures(&rest) {
            found.extend(names.into_iter().map(|n| (m[1].to_owned(), keys.get(&n).cloned().unwrap_or_default())));
        }
    }
    found
}

fn names(plan: &Value) -> Vec<&Value> {
    plan.as_array().into_iter().flatten().collect()
}

fn planned(event: &Value) -> BTreeSet<String> {
    event["properties"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn code(plan: &Path, source: &Path, out: &Path) -> Result<i32> {
    let plan = read_json(plan)?;
    let mut paths = Vec::new();
    files(source, &["swift", "kt", "java"], &mut paths);
    if paths.is_empty() {
        return Err(format!("no Swift, Kotlin or Java files in {}", source.display()));
    }
    let mut sent: BTreeMap<String, (BTreeSet<String>, String)> = BTreeMap::new();
    let mut corpus = String::new();
    for p in &paths {
        let text = read(p)?;
        if text.contains("var eventName") {
            let file = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            for (event, keys) in swift_events(&text) {
                sent.entry(event).or_insert_with(|| (BTreeSet::new(), file.clone())).0.extend(keys);
            }
        }
        corpus.push_str(&text);
    }
    let mut rows = Vec::new();
    for e in names(&plan) {
        let name = e["name"].as_str().unwrap_or_default();
        let mut row = json!({"event": name, "kind": e["kind"]});
        if let Some((keys, file)) = sent.get(name) {
            let mut want = planned(e);
            want.remove("app theme");
            row["status"] = json!("in_code");
            row["file"] = json!(file);
            row["missing_keys"] = json!(want.difference(keys).collect::<Vec<_>>());
            row["extra_keys"] = json!(keys.difference(&want).collect::<Vec<_>>());
        } else if corpus.contains(&format!("\"{name}\"")) {
            row["status"] = json!("literal_only");
        } else {
            row["status"] = json!(if e["kind"] == "sdk" { "sdk_auto" } else { "not_in_code" });
        }
        rows.push(row);
    }
    let known: BTreeSet<&str> = names(&plan).into_iter().filter_map(|e| e["name"].as_str()).collect();
    let unplanned: Vec<&String> = sent.keys().filter(|n| !known.contains(n.as_str())).collect();
    write(out, &format!("{:#}\n", json!({"events": rows, "unplanned": unplanned})))?;
    let app: Vec<&Value> = rows.iter().filter(|r| r["kind"] != "backend").collect();
    let count = |s: &str| app.iter().filter(|r| r["status"] == s).count();
    let some = |v: &Value| v.as_array().is_some_and(|l| !l.is_empty());
    let wrong: Vec<_> = app.iter().filter(|r| some(&r["missing_keys"]) || some(&r["extra_keys"])).collect();
    println!(
        "CODE client+sdk={} in_code={} literal_only={} sdk_auto={} not_in_code={} key_mismatch={} unplanned={} out={}",
        app.len(), count("in_code"), count("literal_only"), count("sdk_auto"), count("not_in_code"), wrong.len(), unplanned.len(), out.display()
    );
    for r in app.iter().filter(|r| r["status"] == "not_in_code") {
        println!("  MISSING   {}", r["event"].as_str().unwrap_or_default());
    }
    for r in wrong {
        println!(
            "  KEYS      {} ({}): plan-only {} code-only {}",
            r["event"].as_str().unwrap_or_default(), r["file"].as_str().unwrap_or_default(), r["missing_keys"], r["extra_keys"]
        );
    }
    for n in unplanned {
        println!("  UNPLANNED {n} ({})", sent[n].1);
    }
    Ok(0)
}

// MARK: - key

/// Exit 2: the build sends to production.
fn key(app: &Path, project: &Path, name: &str) -> Result<i32> {
    let info = plist::Value::from_file(app.join("Info.plist")).map_err(|e| format!("{}: {e}", app.display()))?;
    let key = info.as_dictionary().and_then(|d| d.get(name)).and_then(plist::Value::as_string).unwrap_or_default().trim().to_owned();
    if key.is_empty() {
        println!("KEY none: {name} is empty in {}; the SDK sends nothing", app.display());
        return Ok(1);
    }
    let start: String = key.chars().take(4).collect();
    let line = Regex::new(&format!(r"(?m)^\s*{}\s*=\s*(\S+)", regex::escape(name))).map_err(|e| e.to_string())?;
    let mut configs = Vec::new();
    files(project, &["xcconfig"], &mut configs);
    configs.retain(|c| c.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("prod")));
    for c in &configs {
        if line.captures_iter(&read(c)?).any(|m| m[1] == key) {
            println!("KEY production {start}…: refusing to test against production data");
            return Ok(2);
        }
    }
    if configs.is_empty() {
        println!("KEY unknown {start}…: {} has no production xcconfig to compare with; ask which project this key is", project.display());
        return Ok(1);
    }
    println!("KEY ok {start}… (not a production key)");
    Ok(0)
}

// MARK: - match

fn value(raw: &str) -> Value {
    let raw = raw.trim();
    match raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(text) => json!(text.replace("\\\"", "\"")),
        None => match serde_json::from_str::<Value>(raw) {
            Ok(v @ (Value::Bool(_) | Value::Number(_))) => v,
            _ => json!(raw),
        },
    }
}

/// JSON (`{"a": 1}`), what Swift prints (`["a": 1]`) or what Kotlin prints (`{a=1}`).
fn parameters(text: &str) -> Map<String, Value> {
    if let Ok(Value::Object(m)) = serde_json::from_str(text) {
        return m;
    }
    let found: Map<String, Value> = PAIR.captures_iter(text).map(|m| (m[1].to_owned(), value(&m[2]))).collect();
    if found.is_empty() && text.starts_with('{') {
        let inside = text.trim_start_matches('{').trim_end_matches('}');
        return inside.split(", ").filter_map(|p| p.split_once('=')).map(|(k, v)| (k.trim().to_owned(), value(v))).collect();
    }
    found
}

type Fired = Vec<(String, Vec<Map<String, Value>>)>;

/// The events of some logs, in the order they first fired.
fn fired(text: &str, line: &Regex, into: &mut Fired) {
    for l in text.lines() {
        // Swift's `print` of an escaped text; JSON keeps its own escapes.
        let plain = l.replace("\\\"", "\"");
        let Some((m, text)) = line.captures(l).map(|m| (m, l)).or_else(|| line.captures(&plain).map(|m| (m, plain.as_str()))) else { continue };
        let Some(event) = m.name("event") else { continue };
        let mut sent = m.name("params").map(|p| parameters(p.as_str())).unwrap_or_default();
        if sent.is_empty() && text == l {
            sent = line.captures(&plain).and_then(|m| m.name("params").map(|p| parameters(p.as_str()))).unwrap_or_default();
        }
        let event = event.as_str().to_owned();
        match into.iter_mut().find(|(n, _)| *n == event) {
            Some((_, hits)) => hits.push(sent),
            None => into.push((event, vec![sent])),
        }
    }
}

/// `%41` and `+` of a form field.
fn form_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => match std::str::from_utf8(bytes.get(i + 1..i + 3).unwrap_or_default()).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(b) => {
                    out.push(b);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A request body as text: a proxy may keep it base64, and gzipped.
fn body_text(post: &Value) -> Option<String> {
    let text = post["text"].as_str()?;
    let bytes = if post["encoding"] == "base64" {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(text.trim()).ok()?
    } else {
        text.as_bytes().to_vec()
    };
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut plain = String::new();
        flate2::read::GzDecoder::new(bytes.as_slice()).read_to_string(&mut plain).ok()?;
        return Some(plain);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Amplitude's events in one request body: JSON `{"events": […]}` (HTTP API v2, batch) or a form whose `e` is
/// the JSON list (older SDKs).
fn sent_events(post: &Value) -> Vec<Value> {
    let form = |text: &str| -> Option<Value> {
        let e = text.split('&').find_map(|p| p.strip_prefix("e="))?;
        serde_json::from_str(&form_decoded(e)).ok()
    };
    let parsed = body_text(post).and_then(|t| serde_json::from_str::<Value>(&t).ok().or_else(|| form(&t)));
    let from_params = || {
        let e = post["params"].as_array()?.iter().find(|p| p["name"] == "e")?;
        serde_json::from_str(&form_decoded(e["value"].as_str()?)).ok()
    };
    let list = match parsed.or_else(from_params) {
        Some(Value::Object(mut o)) => o.remove("events").unwrap_or_default(),
        Some(v @ Value::Array(_)) => v,
        _ => Value::Null,
    };
    list.as_array().into_iter().flatten().filter(|e| e["event_type"].is_string()).cloned().collect()
}

/// The Amplitude events a proxy recorded (HAR), whatever the server's address; `who` keeps one user or device id.
fn har_fired(text: &str, path: &Path, who: Option<&str>, into: &mut Fired) -> Result<usize> {
    let har: Value = serde_json::from_str(text).map_err(|e| format!("{} is not a HAR file: {e}", path.display()))?;
    let entries = har["log"]["entries"].as_array().ok_or(format!("{} is not a HAR file: no log.entries", path.display()))?;
    let mut requests = 0;
    for entry in entries {
        let events = sent_events(&entry["request"]["postData"]);
        requests += usize::from(!events.is_empty());
        for e in events {
            let id = |k: &str| e[k].as_str().map(str::to_owned);
            if who.is_some_and(|w| id("user_id").as_deref() != Some(w) && id("device_id").as_deref() != Some(w)) {
                continue;
            }
            let event = e["event_type"].as_str().unwrap_or_default().to_owned();
            let sent = e["event_properties"].as_object().cloned().unwrap_or_default();
            match into.iter_mut().find(|(n, _)| *n == event) {
                Some((_, hits)) => hits.push(sent),
                None => into.push((event, vec![sent])),
            }
        }
    }
    Ok(requests)
}

struct Row {
    event: String,
    status: &'static str,
    detail: String,
    payload: String,
}

fn verdicts(plan: &Value, fired: &Fired, expect: Option<&Value>) -> Vec<Row> {
    let plan: HashMap<&str, &Value> = names(plan).into_iter().filter_map(|e| Some((e["name"].as_str()?, e))).collect();
    let expected: Vec<Value> = match expect {
        Some(e) => names(e).into_iter().cloned().collect(),
        None => fired.iter().map(|(n, _)| json!({"event": n})).collect(),
    };
    let mut rows = Vec::new();
    for item in &expected {
        let event = item["event"].as_str().unwrap_or_default().to_owned();
        let Some((_, hits)) = fired.iter().find(|(n, _)| *n == event) else {
            rows.push(Row { event, status: "MISSING", detail: "not fired".into(), payload: String::new() });
            continue;
        };
        let want: BTreeSet<String> = plan.get(event.as_str()).map(|e| planned(e)).unwrap_or_default();
        let mut problems = Vec::new();
        // Every firing must carry the planned keys.
        let skip = |k: &&String| ENRICHED.contains(&k.as_str());
        let lacking: BTreeSet<&String> = want.iter().filter(|k| !skip(k) && hits.iter().any(|h| !h.contains_key(*k))).collect();
        if !lacking.is_empty() {
            problems.push(format!("missing keys {lacking:?}"));
        }
        let extra: BTreeSet<&String> = hits.iter().flat_map(Map::keys).filter(|k| !skip(k) && !want.contains(*k)).collect();
        if !extra.is_empty() {
            problems.push(format!("unplanned keys {extra:?}"));
        }
        for (k, v) in item["params"].as_object().into_iter().flatten() {
            let last = hits.last().and_then(|h| h.get(k)).unwrap_or(&Value::Null);
            if !hits.iter().any(|h| h.get(k) == Some(v)) {
                problems.push(format!("{k}={last}, want {v}"));
            }
        }
        let status = if !plan.contains_key(event.as_str()) {
            "UNPLANNED"
        } else if !problems.is_empty() {
            "FAIL"
        } else if item["once"] == true && hits.len() > 1 {
            problems.push(format!("fired {}x", hits.len()));
            "DUPLICATE"
        } else {
            "PASS"
        };
        rows.push(Row { event, status, detail: problems.join("; "), payload: json!(hits.last()).to_string() });
    }
    if expect.is_some() {
        for (n, hits) in fired.iter().filter(|(n, _)| !expected.iter().any(|e| e["event"] == n.as_str())) {
            let status = if plan.contains_key(n.as_str()) { "EXTRA" } else { "UNPLANNED" };
            rows.push(Row { event: n.clone(), status, detail: format!("fired {}x", hits.len()), payload: String::new() });
        }
    }
    rows
}

fn compare(events: &str, logs: &[&str], expect: Option<&str>, line: &str, who: Option<&str>, out: &Path) -> Result<i32> {
    if events == "-" && expect.is_some() {
        return Err("--expect needs a plan (events.json), not -".into());
    }
    let line = Regex::new(line).map_err(|e| format!("--line is not a regex: {e}"))?;
    if !line.capture_names().flatten().any(|n| n == "event") {
        return Err("--line needs a group (?P<event>…), and may have (?P<params>…)".into());
    }
    let mut found = Fired::new();
    let mut requests = 0;
    for path in logs.iter().map(Path::new) {
        let mut paths = Vec::new();
        if path.is_dir() {
            files(path, &["log", "har"], &mut paths);
        } else {
            paths.push(path.to_owned());
        }
        for p in paths {
            let text = read(&p)?;
            if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("har")) {
                requests += har_fired(&text, &p, who, &mut found)?;
            } else {
                fired(&text, &line, &mut found);
            }
        }
    }
    let captured: usize = found.iter().map(|(_, h)| h.len()).sum();
    if captured == 0 {
        if requests > 0 {
            println!("MATCH captured=0: the HAR has {requests} Amplitude requests, none from --who {}", who.unwrap_or("-"));
        } else {
            println!("MATCH captured=0: no tracking lines and no Amplitude requests; run the flow with --log, check that the build prints them, give their shape with --line, or record the phone's traffic as HAR");
        }
        return Ok(1);
    }
    if events == "-" {
        let mut report = "| Event | Fired | Last payload |\n| --- | --- | --- |\n".to_owned();
        for (n, hits) in &found {
            report += &format!("| {n} | {}x | `{}` |\n", hits.len(), json!(hits.last()));
        }
        write(out, &report)?;
        println!("MATCH captured={captured} distinct={} plan=none report={}", found.len(), out.display());
        for (n, hits) in &found {
            println!("  FIRED     {n} x{}", hits.len());
        }
        return Ok(0);
    }
    let expect = expect.map(|e| read_json(Path::new(e))).transpose()?;
    let rows = verdicts(&read_json(Path::new(events))?, &found, expect.as_ref());
    let mut report = "| Event | Status | Detail | Last payload |\n| --- | --- | --- | --- |\n".to_owned();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &rows {
        *counts.entry(r.status).or_default() += 1;
        let payload = if r.payload.is_empty() { String::new() } else { format!("`{}`", r.payload) };
        report += &format!("| {} | {} | {} | {payload} |\n", r.event, r.status, r.detail);
    }
    write(out, &report)?;
    let counts: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!("MATCH captured={captured} distinct={} {} report={}", found.len(), counts.join(" "), out.display());
    for r in rows.iter().filter(|r| r.status != "PASS") {
        println!("  {:9} {}: {}", r.status, r.event, r.detail);
    }
    Ok(i32::from(rows.iter().any(|r| matches!(r.status, "MISSING" | "FAIL"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(text: &str) -> Cell {
        Cell { text: text.into(), struck: false }
    }

    #[test]
    fn a_plan_s_rows_become_events() {
        let head = ["Category", "Event Name (Display)", "Ingested Name", "Source", "Event Properties"].map(cell).to_vec();
        let good = ["Home", "Home Viewed", "home_viewed", "iOS", "1. plan (free/pro)\n2) sign-in method\nfrom - where"].map(cell).to_vec();
        let mut gone = good.clone();
        gone[1].struck = true;
        let backend = ["x", "Paid", "paid", "Backend HTTP API"].map(cell).to_vec();
        let found = events(&[head, good, gone, backend, ["x", "No ingest"].map(cell).to_vec()]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["properties"], json!(["plan", "sign-in method", "from"]));
        assert_eq!((found[0]["kind"].as_str(), found[1]["kind"].as_str()), (Some("client"), Some("backend")));
        assert_eq!((column("A1"), column("AB12"), column("1")), (Some(0), Some(27), None));
    }

    #[test]
    fn swift_switches_name_their_events_and_keys() {
        let text = "enum E {\n var eventName: String {\n switch self {\n case .home: return \"Home\"\n case .a, .b:\n return \"AB\"\n }\n }\n var parameters: [String: Any] {\n switch self {\n case let .home(p): return [\"plan\": p]\n case .a: return [\"x\": 1]\n case .b: return [:]\n }\n }\n}";
        let found = swift_events(text);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0], ("Home".into(), BTreeSet::from(["plan".to_owned()])));
        assert_eq!(found[1], ("AB".into(), BTreeSet::from(["x".to_owned()])));
    }

    #[test]
    fn a_line_is_read_however_the_app_prints_it() {
        let line = Regex::new(LINE).unwrap();
        let mut found = Fired::new();
        let log = "x [TRACKING][Amplitude] event=Home Viewed params=[\"plan\": \"pro\", \"n\": 2, \"ok\": true]\n\
                   D/T: [TRACKING][Amplitude] event=J params={\"a\":\"say \\\"hi\\\"\"}\n\
                   D/T: [TRACKING][Amplitude] event=K params={a=1, b=two}\nnoise";
        fired(log, &line, &mut found);
        assert_eq!(json!(found[0].1[0]), json!({"plan": "pro", "n": 2, "ok": true}));
        assert_eq!(json!(found[1].1[0]), json!({"a": "say \"hi\""}));
        assert_eq!(json!(found[2].1[0]), json!({"a": 1, "b": "two"}));
    }

    #[test]
    fn each_event_gets_its_verdict() {
        let plan = json!([{"name": "A", "properties": ["k", "app theme"]}, {"name": "B", "properties": []}, {"name": "C", "properties": []},
                          {"name": "D", "properties": ["k"]}]);
        let k = |v: i64| json!({"k": v}).as_object().unwrap().clone();
        let got: Fired = vec![
            ("A".into(), vec![k(1)]),
            ("B".into(), vec![Map::new(), Map::new()]),
            ("D".into(), vec![Map::new(), k(1)]),
            ("X".into(), vec![Map::new()]),
        ];
        let expect = json!([{"event": "A", "params": {"k": 1}}, {"event": "A", "params": {"k": 2}}, {"event": "B", "once": true}, {"event": "C"}, {"event": "D"}]);
        let statuses: Vec<_> = verdicts(&plan, &got, Some(&expect)).iter().map(|r| r.status).collect();
        assert_eq!(statuses, ["PASS", "FAIL", "DUPLICATE", "MISSING", "FAIL", "UNPLANNED"]);
    }

    #[test]
    fn a_proxy_s_har_gives_the_events_the_app_sent() {
        use base64::Engine;
        use std::io::Write;
        let v2 = json!({"api_key": "k", "events": [
            {"event_type": "Home Viewed", "user_id": "u1", "event_properties": {"plan": "pro"}},
            {"event_type": "Paywall Shown", "device_id": "d2", "event_properties": {"from": "home"}}]});
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(v2.to_string().as_bytes()).unwrap();
        let zipped = base64::engine::general_purpose::STANDARD.encode(gz.finish().unwrap());
        let old = format!("client=x&e={}&v=2", "%5B%7B%22event_type%22%3A%22Old+SDK%22%2C%22user_id%22%3A%22u1%22%7D%5D");
        let har = json!({"log": {"entries": [
            {"request": {"url": "https://api2.amplitude.com/2/httpapi", "postData": {"text": v2.to_string()}}},
            {"request": {"url": "https://tracking.example.com/batch", "postData": {"text": zipped, "encoding": "base64"}}},
            {"request": {"url": "https://api2.amplitude.com/", "postData": {"text": old}}},
            {"request": {"url": "https://example.com/other", "postData": {"text": "{\"events\": [{\"name\": \"x\"}]}"}}},
            {"request": {"url": "https://example.com/get"}}]}}).to_string();
        let mut all = Fired::new();
        assert_eq!(har_fired(&har, Path::new("a.har"), None, &mut all), Ok(3));
        let names: Vec<_> = all.iter().map(|(n, h)| (n.as_str(), h.len())).collect();
        assert_eq!(names, [("Home Viewed", 2), ("Paywall Shown", 2), ("Old SDK", 1)]);
        assert_eq!(json!(all[0].1[0]), json!({"plan": "pro"}));
        let mut mine = Fired::new();
        har_fired(&har, Path::new("a.har"), Some("u1"), &mut mine).unwrap();
        let names: Vec<_> = mine.iter().map(|(n, h)| (n.as_str(), h.len())).collect();
        assert_eq!(names, [("Home Viewed", 2), ("Old SDK", 1)]);
        assert!(har_fired("{}", Path::new("b.har"), None, &mut mine).unwrap_err().contains("no log.entries"));
        assert_eq!(form_decoded("a%20b+c%zz%4"), "a b c%zz%4");
    }
}
