//! An Android phone or emulator (Android 10 or later) over adb. android/FastAgent.java runs on it as the shell
//! user, from a file that is deleted as it starts: nothing is installed.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ictl_device::Button;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use crate::adb;
use crate::phone::{Result, note_failure};
use crate::screen::{Frame, Node, Screen};

/// FastAgent.java, compiled by android/build.sh.
const AGENT: &[u8] = include_bytes!("../android/agent.dex");
const ANSWER_WAIT: Duration = Duration::from_secs(12);
/// A list at its end springs back this long after the finger lifts, and swallows a touch meanwhile; its views
/// do not tell.
const SPRING: Duration = Duration::from_millis(700);
/// A screen turns itself off after 15 s at the least.
const WAKE_EVERY: Duration = Duration::from_secs(8);
const WAKE: u64 = 224;
const HELD: &str = "another UI test (Appium, Maestro, uiautomator, Android Studio) holds this phone: stop it";
const TYPE_APPLICATION: i64 = 1;
const TYPE_INPUT_METHOD: i64 = 2;
const TYPE_SYSTEM: i64 = 3;

/// Whose windows ask the user something over the app: permissions, installs, crashes.
fn asks(package: &str) -> bool {
    package == "android" || package.ends_with(".permissioncontroller") || package.ends_with(".packageinstaller")
}

pub struct Android {
    serial: String,
    agent: Option<BufReader<TcpStream>>,
    /// Pixels in a point (dp), at the last read.
    scale: f64,
    /// Android names its apps where an iPhone numbers their processes: each name's number.
    numbers: HashMap<String, u64>,
    /// Where the app's log goes, and the phone's clock when that began.
    log: Option<(std::path::PathBuf, String)>,
    dragged: Option<Instant>,
    woken: Option<Instant>,
    /// Apps this ended: what another app shows in their tasks outlives them.
    ended: std::collections::HashSet<String>,
    /// The activity each app starts with.
    entries: HashMap<String, String>,
}

fn checked(package: &str) -> Result<&str> {
    let plain = !package.is_empty() && package.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    if plain { Ok(package) } else { Err(format!("'{package}' is not an Android app id")) }
}

impl Android {
    pub async fn open(serial: &str) -> Result<Self> {
        let mut phone = Android { serial: serial.to_owned(), agent: None, scale: 0.0, numbers: HashMap::new(), log: None, dragged: None, woken: None, ended: Default::default(), entries: HashMap::new() };
        // Nothing can be read or touched with the screen off; a lock without a secret goes away.
        adb::run(serial, "input keyevent 224; wm dismiss-keyguard").await?;
        phone.agent().await?;
        Ok(phone)
    }

    async fn agent(&mut self) -> Result<&mut BufReader<TcpStream>> {
        let began = Instant::now();
        while self.agent.is_none() {
            let start = async {
                let size = AGENT.len();
                let command = format!(
                    "p=/data/local/tmp/anytap-$$.dex; head -c {size} > $p && CLASSPATH=$p exec app_process / FastAgent 2>/dev/null"
                );
                let mut stream = adb::start(&self.serial, &command).await?;
                stream.write_all(AGENT).await.map_err(|e| format!("adb stopped answering: {e}"))?;
                let mut agent = BufReader::new(stream);
                let mut line = String::new();
                agent.read_line(&mut line).await.map_err(|e| format!("adb stopped answering: {e}"))?;
                let hello: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                match hello["error"].as_str() {
                    None if hello["ready"] == true => Ok(agent),
                    Some(e) if e.contains("already registered") => {
                        Err(HELD.into())
                    }
                    Some(e) => Err(format!("the phone's screen cannot be read: {e}")),
                    None => Err(format!("the phone could not run the agent: {}", line.trim())),
                }
            };
            let agent: Result<_> = timeout(ANSWER_WAIT, start).await.unwrap_or(Err("the phone did not start the agent in time".into()));
            match agent {
                Ok(agent) => self.agent = Some(agent),
                // The one before may take a moment to end.
                Err(e) if e == HELD && began.elapsed() < Duration::from_secs(4) => sleep(Duration::from_millis(200)).await,
                Err(e) => {
                    note_failure();
                    return Err(e);
                }
            }
        }
        Ok(self.agent.as_mut().expect("just started"))
    }

    /// One request to the agent. What failed is never repeated: a touch may have arrived.
    async fn ask(&mut self, request: Value) -> Result<Value> {
        let agent = self.agent().await?;
        let work = async {
            agent.get_mut().write_all(format!("{request}\n").as_bytes()).await?;
            let mut line = String::new();
            agent.read_line(&mut line).await?;
            std::io::Result::Ok(line)
        };
        let answer = match timeout(ANSWER_WAIT, work).await {
            Ok(Ok(line)) => serde_json::from_str::<Value>(&line).ok(),
            _ => None,
        };
        let Some(answer) = answer else {
            // What it might still say would be taken for the next answer.
            self.agent = None;
            note_failure();
            return Err("the Android phone stopped answering (unplugged, or another UI test took it over?)".into());
        };
        if let Some(e) = answer["error"].as_str() {
            note_failure();
            return Err(e.to_owned());
        }
        Ok(answer)
    }

    /// A request that only reads: once more, on a new agent, when the old one is gone.
    async fn look(&mut self, request: Value) -> Result<Value> {
        match self.ask(request.clone()).await {
            Err(_) if self.agent.is_none() => self.ask(request).await,
            r => r,
        }
    }

    async fn shell(&self, command: &str) -> Result<String> {
        adb::text(&self.serial, command).await
    }

    fn number(&mut self, package: &str) -> u64 {
        let next = self.numbers.len() as u64 + 1;
        *self.numbers.entry(package.to_owned()).or_insert(next)
    }

    pub async fn close(&mut self) {
        // The agent ends when its input does. Gone for good, it leaves the phone free for the next one.
        if let Some(mut agent) = self.agent.take() {
            let _ = agent.get_mut().shutdown().await;
            let _ = timeout(Duration::from_secs(1), agent.read_to_end(&mut Vec::new())).await;
        }
    }

    pub async fn refresh(&mut self) {
        if self.agent.is_some() {
            let _ = self.look(json!({"op": "front"})).await;
        }
    }

    /// Keeps the screen on; one that was off is turned on, and a lock without a secret opened.
    async fn wake(&mut self) -> Result<()> {
        if self.woken.is_some_and(|t| t.elapsed() < WAKE_EVERY) {
            return Ok(());
        }
        self.woken = Some(Instant::now());
        let off = !self.shell("dumpsys power | grep -m1 mWakefulness=").await?.contains("Awake");
        if off {
            self.shell("input keyevent 224; wm dismiss-keyguard").await?;
            sleep(Duration::from_millis(500)).await;
        } else {
            if self.press_key(WAKE, 0).await.is_err() {
                // Some phones take no keys; what the caller does next may still work.
                crate::phone::take_failure();
            }
        }
        Ok(())
    }

    pub async fn keep_awake(&mut self) {
        let _ = self.wake().await;
    }

    pub async fn read(&mut self) -> Result<Screen> {
        self.wake().await?;
        let dump = self.look(json!({"op": "dump"})).await?;
        self.scale = dump["dpi"].as_f64().unwrap_or(160.0) / 160.0;
        Ok(screen(&dump, self.scale))
    }

    async fn pixels(&mut self, (x, y): (f64, f64)) -> Result<[f64; 2]> {
        if self.scale == 0.0 {
            self.read().await?;
        }
        Ok([x * self.scale, y * self.scale])
    }

    async fn gesture(&mut self, from: (f64, f64), to: (f64, f64), how: Value) -> Result<()> {
        let mut request = how;
        request["op"] = json!("gesture");
        request["from"] = json!(self.pixels(from).await?);
        request["to"] = json!(self.pixels(to).await?);
        match self.ask(request.clone()).await {
            // A busy phone; the finger never landed.
            Err(e) if e.contains("refused the touch") => {
                crate::phone::take_failure();
                sleep(Duration::from_millis(500)).await;
                self.ask(request).await.map(|_| ())
            }
            r => r.map(|_| ()),
        }
    }

    async fn settle(&mut self) {
        if let Some(t) = self.dragged.take() {
            sleep(SPRING.saturating_sub(t.elapsed())).await;
        }
    }

    pub async fn tap(&mut self, p: (f64, f64)) -> Result<()> {
        self.settle().await;
        self.gesture(p, p, json!({"hold": 50})).await
    }

    pub async fn double_tap(&mut self, p: (f64, f64)) -> Result<()> {
        self.settle().await;
        self.gesture(p, p, json!({"hold": 40, "taps": 2})).await
    }

    pub async fn long_press(&mut self, p: (f64, f64), seconds: f64) -> Result<()> {
        self.settle().await;
        self.gesture(p, p, json!({"hold": (seconds.clamp(0.0, 10.0) * 1000.0) as u64})).await
    }

    pub async fn drag(&mut self, from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()> {
        let hold = (hold.clamp(0.0, 5.0) * 1000.0) as u64;
        // A slow finger means no fling; Android flings unless it rests before it lifts.
        let rest = if hold > 0 || seconds >= 0.5 { 120 } else { 0 };
        let ms = (seconds.clamp(0.02, 5.0) * 1000.0) as u64;
        let r = self.gesture(from, to, json!({"hold": hold, "ms": ms, "rest": rest})).await;
        self.dragged = Some(Instant::now());
        r
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        // A long text takes a while to type.
        let mut part = String::new();
        for c in text.chars() {
            part.push(c);
            if part.chars().count() == 100 {
                self.write(&std::mem::take(&mut part)).await?;
            }
        }
        if !part.is_empty() {
            self.write(&part).await?;
        }
        Ok(())
    }

    async fn write(&mut self, text: &str) -> Result<()> {
        let mut tries = 0;
        loop {
            match self.ask(json!({"op": "text", "text": text})).await {
                // A field that has just appeared takes nothing yet.
                Err(e) if tries < 5 && (e.contains("refused the text") || e.contains("no text field")) => {
                    crate::phone::take_failure();
                    tries += 1;
                    sleep(Duration::from_millis(300)).await;
                }
                r => return r.map(|_| ()),
            }
        }
    }

    pub async fn press_key(&mut self, code: u64, meta: u64) -> Result<()> {
        self.ask(json!({"op": "key", "code": code, "meta": meta})).await.map(|_| ())
    }

    pub async fn key(&mut self, usage: u64, modifiers: &[u64]) -> Result<()> {
        let code = key_code(usage).ok_or("Android has no such key")?;
        let meta = modifiers.iter().fold(0, |meta, m| {
            meta | match m {
                0xE1 => 0x41, // shift
                0xE2 => 0x12, // alt
                // Command is what Android does with Control.
                _ => 0x3000,
            }
        });
        self.press_key(code, meta).await
    }

    pub async fn press(&mut self, button: Button) -> Result<()> {
        let code = match button {
            Button::Home => 3,
            Button::VolumeUp => 24,
            Button::VolumeDown => 25,
            Button::Lock => 223,
            #[allow(unreachable_patterns)]
            _ => return Err("Android has no such button".into()),
        };
        self.press_key(code, 0).await
    }

    pub async fn screenshot(&mut self) -> Result<Vec<u8>> {
        let png = adb::run(&self.serial, "screencap -p 2>/dev/null").await?;
        // A screen that shows a password, a payment or a film may not be captured.
        if png.starts_with(b"\x89PNG") { Ok(png) } else { Err("the phone did not give a screenshot".into()) }
    }

    pub async fn frontmost(&mut self) -> Result<i64> {
        let front = self.look(json!({"op": "front"})).await?["front"].as_str().unwrap_or_default().to_owned();
        Ok(self.number(&front) as i64)
    }

    /// What starts `package` from the home screen.
    async fn entry(&mut self, package: &str) -> Result<String> {
        if let Some(known) = self.entries.get(package) {
            return Ok(known.clone());
        }
        let found = self
            .shell(&format!(
                "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.LAUNCHER {}",
                checked(package)?
            ))
            .await?;
        found
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with(&format!("{package}/")))
            .map(str::to_owned)
            .ok_or(format!("could not launch {package} (is it installed?)"))
            .inspect(|entry| {
                self.entries.insert(package.to_owned(), entry.clone());
            })
    }

    async fn start(&self, what: &str, arguments: &[String]) -> Result<()> {
        let extra: Vec<String> = arguments.iter().map(|a| adb::quoted(a)).collect();
        let said = self.shell(&format!("am start -W {what} {} 2>&1", extra.join(" "))).await?;
        match said.lines().find(|l| l.starts_with("Error") || l.contains("Exception")) {
            Some(e) => Err(format!("could not launch: {e}")),
            None => Ok(()),
        }
    }

    pub async fn launch(&mut self, package: &str, arguments: &[String]) -> Result<u64> {
        self.wake().await?;
        self.open_entry(package, &format!("-S {AFRESH}"), arguments).await?;
        Ok(self.number(package))
    }

    async fn open_entry(&mut self, package: &str, how: &str, arguments: &[String]) -> Result<()> {
        let entry = self.entry(package).await?;
        let started = self.start(&format!("{how} -n {}", adb::quoted(&entry)), arguments).await;
        if started.is_err() {
            // An update may have renamed it.
            self.entries.remove(package);
        } else {
            self.ended.remove(package);
        }
        started
    }

    pub async fn activate(&mut self, package: &str, url: Option<&str>) -> Result<u64> {
        if let Some(url) = url {
            self.start(&format!("-a android.intent.action.VIEW -d {} -p {}", adb::quoted(url), checked(package)?), &[]).await?;
        } else {
            let how = if self.ended.contains(package) { AFRESH } else { FROM_HOME };
            self.open_entry(package, how, &[]).await?;
        }
        Ok(self.number(package))
    }

    /// `package`, and what it shows of another app: a screen that app started is in its task.
    pub async fn pids(&mut self, package: &str) -> Result<Vec<u64>> {
        let mut numbers = vec![self.number(checked(package)?)];
        let state = self.shell("dumpsys activity activities").await?;
        if in_front_task(&state, package) {
            numbers.push(self.frontmost().await? as u64);
        }
        Ok(numbers)
    }

    pub async fn start_log(&mut self, to: Option<std::path::PathBuf>) -> Result<()> {
        self.log = match to {
            Some(path) => Some((path, self.shell("date '+%m-%d %H:%M:%S.000'").await?)),
            None => None,
        };
        Ok(())
    }

    pub async fn end_log(&mut self, package: &str) -> Result<()> {
        let Some((path, since)) = self.log.take() else { return Ok(()) };
        let listed = self.shell(&format!("pm list packages -U {}", checked(package)?)).await?;
        let uid = listed
            .lines()
            .find_map(|l| l.trim().strip_prefix(&format!("package:{package} uid:")))
            .ok_or(format!("{package} is not installed"))?
            .to_owned();
        let all = adb::run(&self.serial, &format!("logcat -d -v threadtime -v uid -T {}", adb::quoted(&since))).await?;
        let kept = lines_of(&String::from_utf8_lossy(&all), &uid);
        std::fs::write(&path, kept).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub async fn terminate(&mut self, package: &str) -> Result<()> {
        self.shell(&format!("am force-stop {}", checked(package)?)).await?;
        self.ended.insert(package.to_owned());
        sleep(Duration::from_millis(100)).await;
        Ok(())
    }

    pub async fn app_for_url(&mut self, url: &str) -> Result<String> {
        let found = self
            .shell(&format!("cmd package resolve-activity --brief -a android.intent.action.VIEW -d {}", adb::quoted(url)))
            .await?;
        match found.lines().last().and_then(|l| l.trim().split_once('/')) {
            Some(("android", _)) => Err(format!("several apps on the phone open {url}: choose one in Settings first")),
            Some((package, _)) => Ok(package.to_owned()),
            None => Err(format!("no app on the phone opens {url}")),
        }
    }
}

/// Without the screens its task had: another app's, left on top, would stay there.
const AFRESH: &str = "-a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10008000";
/// As the launcher starts an app: its task comes to the front as it was.
const FROM_HOME: &str = "-a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10200000";

/// The lines of a `logcat -v threadtime -v uid` that the app with this uid wrote.
fn lines_of(log: &str, uid: &str) -> String {
    let number: u64 = uid.split(',').next().and_then(|u| u.parse().ok()).unwrap_or(0);
    let named = format!("u{}_a{}", number / 100_000, (number % 100_000).saturating_sub(10_000));
    log.lines()
        .filter(|l| l.split_whitespace().nth(2).is_some_and(|u| u == named || u.parse() == Ok(number)))
        .flat_map(|l| [l, "\n"])
        .collect()
}

/// Whether an activity of `package` is in the task in front (`dumpsys activity activities`).
fn in_front_task(state: &str, package: &str) -> bool {
    // "topResumedActivity=ActivityRecord{1a2b u0 com.example/.Main t12}"
    let task = |line: &str| -> Option<String> {
        line.split([' ', '}']).find(|w| w.len() > 1 && w.starts_with('t') && w[1..].bytes().all(|b| b.is_ascii_digit())).map(str::to_owned)
    };
    let Some(front) = state.lines().find(|l| l.contains("ResumedActivity")).and_then(task) else { return false };
    let own = format!(" {package}/");
    state.lines().any(|l| l.contains("ActivityRecord{") && l.contains(&own) && task(l).as_ref() == Some(&front))
}

/// Android's code for a USB keyboard usage.
fn key_code(usage: u64) -> Option<u64> {
    Some(match usage {
        0x04..=0x1D => usage - 0x04 + 29,
        0x1E..=0x26 => usage - 0x1E + 8,
        0x27 => 7,
        0x28 => 66,
        0x29 => 111,
        0x2A => 67,
        0x2B => 61,
        0x2C => 62,
        0x4F => 22,
        0x50 => 21,
        0x51 => 20,
        0x52 => 19,
        _ => return None,
    })
}

/// The flow engine's name for a view.
fn kind(n: &Value, in_list: bool) -> &'static str {
    let class = n["class"].as_str().unwrap_or_default();
    let class = class.rsplit('.').next().unwrap_or_default();
    let is = |k: &str| n[k] == true;
    if is("editable") {
        return if is("password") { "SecureTextField" } else { "TextField" };
    }
    if class == "RadioButton" {
        return "RadioButton";
    }
    if is("checkable") && !class.contains("TextView") {
        return "Switch";
    }
    if class == "SeekBar" || class.ends_with("Slider") {
        return "Slider";
    }
    if class.ends_with("Button") {
        return "Button";
    }
    if is("clickable") {
        return if in_list { "Cell" } else { "Button" };
    }
    match class {
        "TextView" | "CheckedTextView" => "StaticText",
        "ImageView" | "Image" => "Image",
        // Compose and web pages name only what a text says.
        _ if n["text"].as_str().is_some() => "StaticText",
        _ => "Other",
    }
}

fn frame(v: &Value, scale: f64) -> Frame {
    let at = |i: usize| v[i].as_f64().unwrap_or(0.0) / scale;
    Frame { x: at(0), y: at(1), w: at(2), h: at(3) }
}

fn screen(dump: &Value, scale: f64) -> Screen {
    let size = |k: &str| dump[k].as_f64().unwrap_or(0.0) / scale;
    let bounds = Frame { x: 0.0, y: 0.0, w: size("width"), h: size("height") };
    let front = dump["front"].as_str().unwrap_or_default();
    let mut s = Screen { bounds, springboard: asks(front), complete: dump["complete"] == true, ..Default::default() };
    for window in dump["windows"].as_array().into_iter().flatten() {
        let place = frame(&window["frame"], scale);
        let package = window["pkg"].as_str().unwrap_or_default();
        let kind_of_window = window["type"].as_i64().unwrap_or(0);
        // The status and navigation bars; the notification shade is a whole screen.
        if kind_of_window == TYPE_SYSTEM && place.h < bounds.h * 0.5 {
            continue;
        }
        let raw = match kind_of_window {
            TYPE_INPUT_METHOD => "Keyboard",
            TYPE_APPLICATION if place.w < bounds.w * 0.98 && place.h < bounds.h * 0.9 && !asks(package) => "Alert",
            _ => "Window",
        };
        let root = s.nodes.len();
        s.nodes.push(Node {
            kind: if raw == "Alert" { "Alert" } else { "Other" },
            raw,
            enabled: true,
            frame: place,
            overlay: asks(package),
            ..Default::default()
        });
        add(&mut s, &window["nodes"], root, asks(package), scale);
    }
    s
}

fn add(s: &mut Screen, nodes: &Value, root: usize, overlay: bool, scale: f64) {
    let none = Vec::new();
    let nodes = nodes.as_array().unwrap_or(&none);
    let first = s.nodes.len();
    let text = |n: &Value, k: &str| {
        n[k].as_str().unwrap_or_default().chars().filter(|c| *c == '\n' || u32::from(*c) >= 0x20).collect::<String>()
    };
    let parent = |n: &Value| n["parent"].as_u64().map(|p| p as usize).filter(|p| *p < nodes.len());
    // The texts inside what can be pressed and has none of its own.
    let mut inside: Vec<Vec<String>> = vec![Vec::new(); nodes.len()];
    for n in nodes {
        let own = Some(text(n, "desc")).filter(|t| !t.is_empty()).unwrap_or_else(|| text(n, "text"));
        let mut up = parent(n);
        while let Some(p) = up.filter(|_| !own.is_empty() && n["editable"] != true) {
            inside[p].push(own.clone());
            if nodes[p]["clickable"] == true {
                break;
            }
            up = parent(&nodes[p]).filter(|q| *q < p);
        }
    }
    for (i, n) in nodes.iter().enumerate() {
        let field = n["editable"] == true;
        let hinting = n["hinting"] == true;
        let hint = if hinting && !n["hint"].is_string() { text(n, "text") } else { text(n, "hint") };
        let shown = if hinting { String::new() } else { text(n, "text") };
        let kind = kind(n, parent(n).is_some_and(|p| nodes[p]["list"] == true));
        let mut label = text(n, "desc");
        if label.is_empty() && !field {
            label = shown.clone();
        }
        if label.is_empty() && field {
            label = hint.clone();
        }
        if label.is_empty() && n["clickable"] == true && inside[i].len() == 1 {
            label = inside[i][0].clone();
        }
        let value = if field {
            shown
        } else if matches!(kind, "Switch" | "RadioButton") {
            if n["checked"] == true { "1".into() } else { "0".into() }
        } else if let Some(range) = n["range"].as_f64() {
            range.to_string()
        } else {
            text(n, "state")
        };
        let id = text(n, "id");
        s.nodes.push(Node {
            label,
            kind,
            raw: kind,
            id: id.split_once(":id/").map_or(id.clone(), |(_, name)| name.to_owned()),
            value,
            placeholder: hint,
            enabled: n["disabled"] != true,
            focused: n["focused"] == true,
            frame: frame(&n["frame"], scale),
            cell: None,
            parent: Some(parent(n).map_or(root, |p| first + p)),
            overlay,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(kind: i64, package: &str, frame: [i64; 4], nodes: Value) -> Value {
        json!({"type": kind, "pkg": package, "frame": frame, "nodes": nodes})
    }

    fn dump(front: &str, windows: Vec<Value>) -> Screen {
        screen(&json!({"width": 1080, "height": 2400, "dpi": 420, "front": front, "complete": true, "windows": windows}), 2.625)
    }

    #[test]
    fn a_view_is_named_as_a_flow_names_it_in_points() {
        let s = dump("app", vec![window(1, "app", [0, 0, 1080, 2400], json!([
            {"parent": -1, "class": "android.widget.FrameLayout", "frame": [0, 0, 1080, 2400]},
            {"parent": 0, "class": "android.view.View", "clickable": true, "frame": [105, 210, 525, 105]},
            {"parent": 1, "class": "android.widget.TextView", "text": "Save", "frame": [105, 210, 525, 105]},
            {"parent": 0, "class": "android.widget.EditText", "editable": true, "text": "Email", "hint": "Email",
             "hinting": true, "focused": true, "id": "app:id/email", "frame": [0, 400, 1080, 105]},
            {"parent": 0, "class": "android.widget.Switch", "checkable": true, "checked": true, "frame": [0, 600, 100, 50]},
        ]))]);
        let save = &s.nodes[2];
        assert_eq!((save.kind, save.label.as_str(), save.frame.key()), ("Button", "Save", [40, 80, 200, 40]));
        let email = s.focused_field().unwrap();
        assert_eq!((email.id.as_str(), email.label.as_str(), email.value.as_str()), ("email", "Email", ""));
        assert_eq!((s.nodes[5].kind, s.nodes[5].value.as_str()), ("Switch", "1"));
        assert!(s.complete && s.alert().is_none() && !s.keyboard_up());
    }

    #[test]
    fn a_dialog_a_permission_and_the_keyboard_are_told_apart() {
        let button = |label: &str| json!([{"parent": -1, "class": "android.widget.Button", "clickable": true,
            "text": label, "frame": [200, 1200, 300, 100]}]);
        let app = window(1, "app", [0, 0, 1080, 2400], json!([]));
        let s = dump("app", vec![app.clone(), window(1, "app", [100, 900, 880, 500], button("OK"))]);
        assert_eq!(s.alert().map(|(_, b)| s.nodes[b[0]].label.clone()), Some("OK".into()));
        let asks = "com.google.android.permissioncontroller";
        let s = dump(asks, vec![app.clone(), window(1, asks, [0, 0, 1080, 2400], button("Allow"))]);
        assert_eq!(s.alert().map(|(_, b)| s.nodes[b[0]].label.clone()), Some("Allow".into()));
        assert!(s.springboard);
        let bar = window(3, "com.android.systemui", [0, 0, 1080, 128], button("12:00"));
        let s = dump("app", vec![app, bar, window(2, "ime", [0, 1500, 1080, 900], json!([]))]);
        assert!(s.keyboard_up() && s.labels().is_empty());
    }

    #[test]
    fn a_screen_another_app_shows_in_the_task_is_the_app_s() {
        let state = "topResumedActivity=ActivityRecord{1 u0 com.search/.Find t12}\n\
            * Hist #1: ActivityRecord{1 u0 com.search/.Find t12}\n* Hist #0: ActivityRecord{2 u0 com.app/.Main t12}\n\
            * Hist #0: ActivityRecord{3 u0 com.other/.Main t9}";
        assert!(in_front_task(state, "com.app"));
        assert!(!in_front_task(state, "com.other"));
        assert!(!in_front_task("", "com.app"));
    }

    #[test]
    fn a_log_is_the_app_s_lines() {
        let log = "--------- beginning of main\n12-11 10:00:00.000 u0_a123  99  99 D T: one\n12-11 10:00:00.000 u0_a12  9  9 D T: two\n12-11 10:00:00.000  1000  9  9 D T: three\n";
        assert_eq!(lines_of(log, "10123"), "12-11 10:00:00.000 u0_a123  99  99 D T: one\n");
        assert!(lines_of(log, "1000").contains("three"));
    }

    #[test]
    fn keys_and_names_reach_the_phone_as_meant() {
        assert_eq!((key_code(0x04), key_code(0x27), key_code(0x28)), (Some(29), Some(7), Some(66)));
        assert!(checked("com.app; reboot").is_err());
        assert_eq!(adb::quoted("it's"), r"'it'\''s'");
    }
}
