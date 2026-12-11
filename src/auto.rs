//! Android Auto: Google's Desktop Head Unit is the car, over the phone's cable. It takes commands on its
//! standard input (a pipe kept in the cache) and gives pictures of the car's screen; what is written there is
//! read by macOS's own text recognition, for Android tells no one what a car's screen holds.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::msg_send;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSRect, NSString};
use serde_json::{Map, Value, json};

use crate::phone::Result;
use crate::screen::Frame;

pub const USAGE: &str = "usage: anytap auto start [--device <name|id>] [--config <file.ini>] | stop | status
       anytap auto do '<action json or array>' [--out <dir>]
         tap_label, wait, wait_absent, assert_absent {\"label\" | \"label_contains\", \"timeout\"}; tap_point {\"x\", \"y\"};
         press_button {\"button\": \"home|back|search|media_play_pause|…\"}; screenshot {\"name\"}; pause {\"seconds\"};
         command {\"command\": \"day|night|mic begin|restrict all|…\"}: any of the Desktop Head Unit's own";
pub const ACTIONS: [&str; 10] = [
    "assert_absent", "command", "labels", "pause", "press_button", "screenshot", "tap_label", "tap_point", "wait", "wait_absent",
];
const CONNECT_WAIT: Duration = Duration::from_secs(40);
const PICTURE_WAIT: Duration = Duration::from_secs(8);

// MARK: - Head unit

struct Car {
    dir: PathBuf,
}

fn sdk() -> PathBuf {
    let set = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().find_map(std::env::var_os).map(PathBuf::from);
    set.unwrap_or_else(|| crate::cli::home().join("Library/Android/sdk"))
}

impl Car {
    fn new() -> Self {
        Car { dir: crate::cli::cache().join("auto") }
    }

    fn pipe(&self) -> PathBuf {
        self.dir.join("in")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }

    /// The running head unit this started.
    fn pid(&self) -> Option<u32> {
        let pid: u32 = std::fs::read_to_string(self.dir.join("pid")).ok()?.trim().parse().ok()?;
        let out = Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).contains("desktop-head-unit").then_some(pid)
    }

    fn start(&self, serial: &str, config: Option<&str>) -> Result<()> {
        if self.pid().is_some() {
            return Ok(());
        }
        let home = sdk().join("extras/google/auto");
        let unit = home.join("desktop-head-unit");
        if !unit.is_file() {
            return Err("Google's Desktop Head Unit is not installed: Android Studio › SDK Manager › SDK Tools › Android Auto Desktop Head Unit Emulator".into());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let pipe = self.pipe();
        let _ = std::fs::remove_file(&pipe);
        if !Command::new("mkfifo").args(["-m", "600"]).arg(&pipe).status().is_ok_and(|s| s.success()) {
            return Err(format!("cannot make {}", pipe.display()));
        }
        // Open both ways, the pipe never ends for the head unit between two commands.
        let input = std::fs::OpenOptions::new().read(true).write(true).open(&pipe).map_err(|e| e.to_string())?;
        let log = std::fs::File::create(self.dir.join("log")).map_err(|e| e.to_string())?;
        let config = config.map(str::to_owned).unwrap_or_else(|| home.join("config/default_720p.ini").to_string_lossy().into_owned());
        let mut child = Command::new(&unit)
            .arg(format!("--usb={serial}"))
            .args(["-c", &config])
            .current_dir(&home)
            .stdin(input)
            .stderr(log.try_clone().map_err(|e| e.to_string())?)
            .stdout(log)
            .process_group(0)
            .spawn()
            .map_err(|e| format!("the Desktop Head Unit could not start: {e}"))?;
        let _ = std::fs::write(self.dir.join("pid"), child.id().to_string());
        let began = Instant::now();
        while !self.log().contains("Verify returned: ok") {
            if child.try_wait().is_ok_and(|s| s.is_some()) || began.elapsed() > CONNECT_WAIT {
                let said = self.log();
                let _ = child.kill();
                self.clean();
                return Err(format!(
                    "the phone did not join the car (unlocked? Android Auto set up?): {}",
                    said.trim().lines().last().unwrap_or("no answer")
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        // The first pictures are black.
        while began.elapsed() < CONNECT_WAIT && self.picture().and_then(|p| lines(&p)).is_ok_and(|l| l.is_empty()) {
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    }

    fn say(&self, command: &str) -> Result<()> {
        if self.pid().is_none() {
            return Err("no car: `anytap auto start` first".into());
        }
        let opened = std::fs::OpenOptions::new().write(true).custom_flags(0x4 /* O_NONBLOCK */).open(self.pipe());
        let mut pipe = opened.map_err(|e| format!("the car stopped listening: {e}"))?;
        pipe.write_all(format!("{}\n", command.replace('\n', " ")).as_bytes()).map_err(|e| format!("the car stopped listening: {e}"))
    }

    fn picture(&self) -> Result<Vec<u8>> {
        let path = self.dir.join("screen.png");
        let _ = std::fs::remove_file(&path);
        self.say(&format!("screenshot {}", path.display()))?;
        let began = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(50));
            // Whole once its last chunk is there.
            if let Ok(png) = std::fs::read(&path)
                && png.ends_with(b"IEND\xaeB`\x82")
            {
                let _ = std::fs::remove_file(&path);
                return Ok(png);
            }
            if began.elapsed() > PICTURE_WAIT {
                return Err("the car gave no picture of its screen (is the phone still connected?)".into());
            }
        }
    }

    fn clean(&self) {
        for name in ["in", "log", "pid", "screen.png"] {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        let _ = std::fs::remove_dir(&self.dir);
    }

    fn stop(&self) {
        let _ = self.say("quit");
        let began = Instant::now();
        while let Some(pid) = self.pid() {
            if began.elapsed() > Duration::from_secs(5) {
                let _ = Command::new("kill").arg(pid.to_string()).status();
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.clean();
    }
}

// MARK: - Reading

/// A line of text in a picture, and where, in its pixels.
#[derive(Debug, Clone)]
struct Line {
    text: String,
    frame: Frame,
}

unsafe extern "C" {
    fn dlopen(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> *mut std::ffi::c_void;
}

fn size(png: &[u8]) -> Option<(f64, f64)> {
    let at = |i: usize| Some(f64::from(u32::from_be_bytes(png.get(i..i + 4)?.try_into().ok()?)));
    Some((at(16)?, at(20)?))
}

fn lines(png: &[u8]) -> Result<Vec<Line>> {
    let (w, h) = size(png).ok_or("the car's picture is broken")?;
    unsafe { dlopen(c"/System/Library/Frameworks/Vision.framework/Vision".as_ptr(), 2) };
    let class = |name| AnyClass::get(name).ok_or("macOS's text recognition is not there");
    let (requests, handlers) = (class(c"VNRecognizeTextRequest")?, class(c"VNImageRequestHandler")?);
    autoreleasepool(|_| unsafe {
        let request: Retained<AnyObject> = msg_send![requests, new];
        let languages = NSArray::from_retained_slice(&[NSString::from_str("en-US"), NSString::from_str("vi-VT")]);
        let _: () = msg_send![&*request, setRecognitionLanguages: &*languages];
        let _: () = msg_send![&*request, setUsesLanguageCorrection: Bool::NO];
        let data = objc2_foundation::NSData::with_bytes(png);
        let options: Retained<NSDictionary> = NSDictionary::new();
        let made: Allocated<AnyObject> = msg_send![handlers, alloc];
        let handler: Retained<AnyObject> = msg_send![made, initWithData: &*data, options: &*options];
        let mut error: *mut NSError = std::ptr::null_mut();
        let all = NSArray::from_retained_slice(&[request.clone()]);
        let ok: Bool = msg_send![&*handler, performRequests: &*all, error: &mut error];
        if !ok.as_bool() {
            let why = if error.is_null() { String::new() } else { (*error).localizedDescription().to_string() };
            return Err(format!("the car's screen could not be read: {why}"));
        }
        let results: Option<Retained<NSArray>> = msg_send![&*request, results];
        let mut found = Vec::new();
        for seen in results.iter().flat_map(|r| r.to_vec()) {
            let best: Retained<NSArray> = msg_send![&*seen, topCandidates: 1usize];
            let Some(best) = best.to_vec().into_iter().next() else { continue };
            let text: Retained<NSString> = msg_send![&*best, string];
            // Parts of the picture, up from its bottom.
            let r: NSRect = msg_send![&*seen, boundingBox];
            let (fw, fh) = (r.size.width * w, r.size.height * h);
            let frame = Frame { x: r.origin.x * w, y: (1.0 - r.origin.y) * h - fh, w: fw, h: fh };
            found.push(Line { text: text.to_string(), frame });
        }
        found.sort_by(|a, b| (a.frame.y, a.frame.x).partial_cmp(&(b.frame.y, b.frame.x)).unwrap_or(std::cmp::Ordering::Equal));
        Ok(found)
    })
}

/// Where what an action names is written. A line's own words come before a line that holds them.
fn wanted<'a>(all: &'a [Line], a: &Map<String, Value>) -> Result<Option<&'a Line>> {
    let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::to_lowercase);
    let is = |l: &&Line, t: &str| l.text.trim().to_lowercase() == *t;
    match (text("label"), text("label_contains")) {
        (Some(t), _) => Ok(all.iter().find(|l| is(l, &t))),
        (None, Some(t)) if !t.is_empty() => Ok(all.iter().find(|l| is(l, &t)).or_else(|| all.iter().find(|l| l.text.to_lowercase().contains(&t)))),
        _ => Err("the step needs \"label\" or \"label_contains\"".into()),
    }
}

// MARK: - Commands

pub fn run(args: &[String]) -> Result<i32> {
    let car = Car::new();
    let get = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    match args.first().map(String::as_str) {
        Some("start") => {
            let (serial, name) = crate::cli::android_phone(get("--device").as_deref())?;
            if serial.starts_with("emulator-") {
                return Err("an emulator has no Android Auto: plug in a phone".into());
            }
            car.start(&serial, get("--config").as_deref())?;
            println!("CAR device={name}");
            Ok(0)
        }
        Some("stop") => {
            car.stop();
            println!("CAR STOPPED");
            Ok(0)
        }
        Some("status") => {
            println!("{}", if car.pid().is_some() { "CAR" } else { "NO CAR" });
            Ok(0)
        }
        Some("do") => {
            let parsed: Value = serde_json::from_str(args.get(1).ok_or(USAGE)?).map_err(|e| format!("the action is not JSON: {e}"))?;
            let actions = parsed.as_array().cloned().unwrap_or_else(|| vec![parsed]);
            let out = get("--out").map(PathBuf::from).unwrap_or_else(|| crate::cli::cache().join("do/car"));
            act(&car, &actions, &out)
        }
        _ => {
            println!("{USAGE}");
            Ok(i32::from(!args.is_empty()))
        }
    }
}

fn act(car: &Car, actions: &[Value], out: &Path) -> Result<i32> {
    if let Some((i, kind)) = actions.iter().map(|a| a["type"].as_str().unwrap_or_default()).enumerate().find(|(_, k)| !ACTIONS.contains(k)) {
        return Err(format!("step {}: the car has no '{kind}'; it has {}", i + 1, ACTIONS.join(", ")));
    }
    crate::guard::check_actions(actions)?;
    if let Some((step, label)) = crate::guard::risky_step(actions) {
        return Err(format!("step {step}: '{label}' looks destructive; send it alone or add \"confirm\": true"));
    }
    let mut shots = Vec::new();
    for (i, a) in actions.iter().enumerate() {
        let empty = Map::new();
        if let Err(e) = step(car, a.as_object().unwrap_or(&empty), i, out, &mut shots) {
            if let Ok(png) = car.picture() {
                let _ = keep(&png, "failure", out, &mut shots);
            }
            println!("FAIL step={} type={} error={e}{}", i + 1, a["type"].as_str().unwrap_or_default(), links(&shots));
            return Ok(1);
        }
    }
    println!("PASS actions={}{}", actions.len(), links(&shots));
    Ok(0)
}

fn links(shots: &[PathBuf]) -> String {
    shots.iter().map(|s| format!(" screenshot={}", crate::cli::link(s))).collect()
}

fn keep(png: &[u8], name: &str, out: &Path, shots: &mut Vec<PathBuf>) -> Result<()> {
    let path = out.join(format!("{}.png", crate::cli::file_name(name)));
    std::fs::create_dir_all(out).and_then(|()| std::fs::write(&path, png)).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    shots.push(path);
    Ok(())
}

fn step(car: &Car, a: &Map<String, Value>, index: usize, out: &Path, shots: &mut Vec<PathBuf>) -> Result<()> {
    let text = |k: &str| a.get(k).and_then(Value::as_str);
    let number = |k: &str| a.get(k).and_then(Value::as_f64);
    let kind = text("type").unwrap_or_default();
    let timeout = Duration::from_secs_f64(number("timeout").unwrap_or(8.0).clamp(0.0, 600.0));
    let began = Instant::now();
    let pause = |seconds: f64| std::thread::sleep(Duration::from_secs_f64(seconds.clamp(0.0, 3600.0)));
    match kind {
        "pause" => pause(number("seconds").unwrap_or(1.0)),
        "command" => car.say(text("command").ok_or("command needs \"command\"")?)?,
        "press_button" => {
            car.say(&format!("keycode {}", text("button").ok_or("press_button needs \"button\"")?))?;
            pause(number("post_delay").unwrap_or(0.8));
        }
        "tap_point" => {
            let (Some(x), Some(y)) = (number("x"), number("y")) else { return Err("tap_point needs x and y".into()) };
            car.say(&format!("tap {} {}", x as i64, y as i64))?;
            pause(number("post_delay").unwrap_or(0.8));
        }
        "screenshot" => {
            let name = text("name").map_or_else(|| format!("car-{:02}", index + 1), str::to_owned);
            keep(&car.picture()?, &name, out, shots)?;
        }
        "labels" => {
            let all: Vec<String> = lines(&car.picture()?)?.into_iter().map(|l| l.text).collect();
            println!("labels={}", json!(all));
        }
        "wait" | "tap_label" | "wait_absent" | "assert_absent" => loop {
            let all = lines(&car.picture()?)?;
            let found = wanted(&all, a)?;
            match (kind, found) {
                ("wait", Some(_)) | ("wait_absent" | "assert_absent", None) => break,
                ("tap_label", Some(l)) => {
                    let (x, y) = l.frame.mid();
                    car.say(&format!("tap {} {}", x as i64, y as i64))?;
                    pause(number("post_delay").unwrap_or(0.8));
                    break;
                }
                _ => {}
            }
            if kind == "assert_absent" || began.elapsed() > timeout {
                let seen: Vec<&str> = all.iter().map(|l| l.text.as_str()).collect();
                let what = if found.is_some() { "still on the car's screen" } else { "not on the car's screen" };
                return Err(format!("{what}; it shows {seen:?}"));
            }
            pause(0.3);
        },
        _ => return Err(format!("the car has no '{kind}'")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_found_by_its_words() {
        let line = |t: &str| Line { text: t.into(), frame: Frame::default() };
        let all = [line("Search here"), line("Search")];
        let find = |v: Value| wanted(&all, v.as_object().unwrap()).map(|l| l.map(|l| l.text.clone()));
        assert_eq!(find(json!({"label": "search"})), Ok(Some("Search".into())));
        assert_eq!(find(json!({"label_contains": "here"})), Ok(Some("Search here".into())));
        assert_eq!(find(json!({"label": "Maps"})), Ok(None));
        assert!(find(json!({})).is_err());
    }

    #[test]
    fn a_picture_says_its_size() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 5, 0, 0, 0, 2, 0xD0]);
        assert_eq!(size(&png), Some((1280.0, 720.0)));
    }
}
