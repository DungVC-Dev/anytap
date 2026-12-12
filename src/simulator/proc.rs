//! Programs, waits and signals; and the few ways of writing values Python had.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::phone::Result;

// MARK: - Signals

/// The signal that arrived: 1 hangup, 2 interrupt, 15 terminate.
static CAUGHT: AtomicU8 = AtomicU8::new(0);
/// The undo runs: a second signal must not cut it short.
static UNDOING: AtomicBool = AtomicBool::new(false);

/// From now on SIGTERM, SIGHUP and SIGINT end the program or wait under way instead of this one.
pub(crate) fn watch_signals() {
    use tokio::signal::unix::{SignalKind, signal};
    let (ready, watching) = channel();
    std::thread::spawn(move || {
        crate::block_on(async {
            let on = |kind| signal(kind).ok();
            let (Some(mut term), Some(mut hup), Some(mut int)) =
                (on(SignalKind::terminate()), on(SignalKind::hangup()), on(SignalKind::interrupt()))
            else {
                return;
            };
            let _ = ready.send(());
            loop {
                let caught = tokio::select! { _ = term.recv() => 15, _ = hup.recv() => 1, _ = int.recv() => 2 };
                let _ = CAUGHT.compare_exchange(0, caught, Ordering::Relaxed, Ordering::Relaxed);
            }
        });
    });
    let _ = watching.recv_timeout(Duration::from_secs(5));
}

pub(crate) fn interrupted() -> Option<String> {
    let name = match CAUGHT.load(Ordering::Relaxed) {
        0 => return None,
        1 => "SIGHUP",
        2 => "SIGINT",
        _ => "SIGTERM",
    };
    Some(format!("interrupted by {name}"))
}

pub(crate) fn undoing() {
    UNDOING.store(true, Ordering::Relaxed);
}

fn check() -> Result<()> {
    match interrupted() {
        Some(why) if !UNDOING.load(Ordering::Relaxed) => Err(why),
        _ => Ok(()),
    }
}

pub(crate) fn sleep(seconds: f64) -> Result<()> {
    #[cfg(test)]
    if tests::faked() {
        return Ok(());
    }
    let end = Instant::now() + span(seconds);
    loop {
        check()?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

pub(crate) fn span(seconds: f64) -> Duration {
    Duration::from_secs_f64(if seconds.is_finite() { seconds.clamp(0.0, 1e9) } else { 0.0 })
}

// MARK: - Programs

#[derive(Debug, Clone, Default)]
pub(crate) struct Output {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Output {
    /// The last line of what it said.
    pub fn detail(&self) -> Option<String> {
        let said = if self.err.is_empty() { &self.out } else { &self.err };
        said.trim().lines().last().map(str::to_owned)
    }

    pub fn failure(&self, args: &[String]) -> String {
        let detail = self.detail().map(|d| format!(": {d}")).unwrap_or_default();
        format!("command failed ({}) {}{detail}", self.code, args.join(" "))
    }
}

pub(crate) fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

#[derive(Default)]
pub(crate) struct Options<'a> {
    pub timeout: Option<f64>,
    pub env: Vec<(String, String)>,
    pub input: Option<&'a str>,
}

/// Its exit code and what it wrote, whatever the code.
pub(crate) fn run_with(args: &[String], options: Options) -> Result<Output> {
    #[cfg(test)]
    if let Some(answer) = tests::answer(args) {
        return answer;
    }
    check()?;
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .envs(options.env)
        .stdin(if options.input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("[Errno 2] No such file or directory: '{}'", args[0]),
            _ => format!("{}: {e}", args[0]),
        })?;
    if let (Some(mut pipe), Some(input)) = (child.stdin.take(), options.input) {
        let input = input.to_owned();
        std::thread::spawn(move || pipe.write_all(input.as_bytes()));
    }
    let (send, said) = channel();
    let (mut out, mut err) = (child.stdout.take().expect("a pipe"), child.stderr.take().expect("a pipe"));
    let other = send.clone();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        let _ = send.send((true, bytes));
    });
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = err.read_to_end(&mut bytes);
        let _ = other.send((false, bytes));
    });
    let began = Instant::now();
    let stop = |child: &mut Child| -> Result<()> {
        let late = options.timeout.is_some_and(|t| began.elapsed() > span(t));
        let why = if late {
            let args: Vec<String> = args.iter().map(|a| quoted(a)).collect();
            Err(format!("Command '[{}]' timed out after {} seconds", args.join(", "), options.timeout.unwrap_or(0.0)))
        } else {
            check()
        };
        if why.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        why
    };
    let mut output = Output::default();
    let mut left = 2;
    while left > 0 {
        match said.recv_timeout(Duration::from_millis(20)) {
            Ok((first, bytes)) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                *(if first { &mut output.out } else { &mut output.err }) = text;
                left -= 1;
            }
            Err(RecvTimeoutError::Timeout) => stop(&mut child)?,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("{}: {e}", args[0]))? {
            use std::os::unix::process::ExitStatusExt;
            output.code = status.code().unwrap_or_else(|| -status.signal().unwrap_or(1));
            return Ok(output);
        }
        stop(&mut child)?;
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) fn run(args: &[&str]) -> Result<Output> {
    run_with(&words(args), Options::default())
}

pub(crate) fn run_for(args: &[&str], timeout: f64) -> Result<Output> {
    run_with(&words(args), Options { timeout: Some(timeout), ..Options::default() })
}

/// [`run`], where another code than 0 is an error.
pub(crate) fn command(args: &[&str]) -> Result<Output> {
    checked(&words(args), Options::default())
}

pub(crate) fn checked(args: &[String], options: Options) -> Result<Output> {
    let output = run_with(args, options)?;
    if output.code == 0 { Ok(output) } else { Err(output.failure(args)) }
}

/// Starts a program whose output nobody reads.
pub(crate) fn start(args: &[String]) -> Option<Child> {
    #[cfg(test)]
    if tests::answer(args).is_some() {
        return None;
    }
    Command::new(&args[0])
        .args(&args[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Waits for it, and kills it when it takes longer.
pub(crate) fn finish(child: &mut Child, timeout: f64) {
    let end = Instant::now() + span(timeout);
    while child.try_wait().is_ok_and(|s| s.is_none()) {
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// MARK: - Values

/// A text as Python writes it in a message.
pub(crate) fn quoted(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "\\'"))
    }
}

pub(crate) fn plain(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(l) => !l.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub(crate) fn float(v: &Value) -> Result<f64> {
    match v {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().parse().map_err(|_| format!("could not convert string to float: '{s}'")),
        _ => Err(format!("a number is needed, not {v}")),
    }
}

/// A number the way `%g` writes it.
pub(crate) fn short(n: f64) -> String {
    if n == 0.0 || !n.is_finite() {
        return if n == 0.0 { "0".into() } else { n.to_string() };
    }
    let places = (5 - n.abs().log10().floor() as i32).clamp(0, 17) as usize;
    let text = format!("{n:.places$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
}

/// JSON in one line, with a space after `,` and `:`.
pub(crate) fn dumps(v: &Value) -> String {
    match v {
        Value::Array(l) => format!("[{}]", l.iter().map(dumps).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => {
            let pairs: Vec<String> =
                m.iter().map(|(k, v)| format!("{}: {}", Value::from(k.as_str()), dumps(v))).collect();
            format!("{{{}}}", pairs.join(", "))
        }
        _ => v.to_string(),
    }
}

/// JSON where every character is ASCII.
pub(crate) fn ascii(json: &str) -> String {
    let mut out = String::new();
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0; 2];
            for unit in c.encode_utf16(&mut units) {
                out += &format!("\\u{unit:04x}");
            }
        }
    }
    out
}

/// As Python's `round`: from the number's exact value, so 110.35 (110.3499…) gives 110.3.
pub(crate) fn rounded(n: f64, places: usize) -> f64 {
    format!("{n:.places$}").parse().unwrap_or(n)
}

/// JSON as Python's `indent=1` writes it, the keys in `first` ahead of the others.
pub(crate) fn pretty(v: &Value, first: &[&str]) -> String {
    indented(v, first, 1)
}

/// [`pretty`] indented by `width`.
pub(crate) fn indented(v: &Value, first: &[&str], width: usize) -> String {
    let mut out = String::new();
    pretty_into(v, first, width, 0, &mut out);
    out
}

fn pretty_into(v: &Value, first: &[&str], width: usize, indent: usize, out: &mut String) {
    let pad = " ".repeat((indent + 1) * width);
    let items: Vec<(Option<&String>, &Value)> = match v {
        Value::Array(items) if !items.is_empty() => items.iter().map(|v| (None, v)).collect(),
        Value::Object(map) if !map.is_empty() => {
            let mut items: Vec<_> = map.iter().map(|(k, v)| (Some(k), v)).collect();
            items.sort_by_key(|(k, _)| first.iter().position(|f| k.is_some_and(|k| k == f)).unwrap_or(first.len()));
            items
        }
        _ => return *out += &v.to_string(),
    };
    let (open, close) = if v.is_array() { ('[', ']') } else { ('{', '}') };
    out.push(open);
    for (i, (key, value)) in items.iter().enumerate() {
        *out += if i > 0 { ",\n" } else { "\n" };
        *out += &pad;
        if let Some(key) = key {
            *out += &format!("{}: ", Value::from(key.as_str()));
        }
        pretty_into(value, first, width, indent + 1, out);
    }
    *out += &format!("\n{}{close}", " ".repeat(indent * width));
}

/// SHA-256, from the system's own library.
pub(crate) struct Sha256([u64; 13]);

unsafe extern "C" {
    fn CC_SHA256_Init(context: *mut u64) -> i32;
    fn CC_SHA256_Update(context: *mut u64, data: *const u8, length: u32) -> i32;
    fn CC_SHA256_Final(digest: *mut u8, context: *mut u64) -> i32;
}

impl Sha256 {
    pub fn new() -> Self {
        // CC_SHA256_CTX is 104 bytes.
        let mut context = [0; 13];
        unsafe { CC_SHA256_Init(context.as_mut_ptr()) };
        Sha256(context)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(1 << 30) {
            unsafe { CC_SHA256_Update(self.0.as_mut_ptr(), part.as_ptr(), part.len() as u32) };
        }
    }

    pub fn hex(mut self) -> String {
        let mut digest = [0u8; 32];
        unsafe { CC_SHA256_Final(digest.as_mut_ptr(), self.0.as_mut_ptr()) };
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    type Fake = Box<dyn FnMut(&[String]) -> Result<Output>>;

    thread_local! {
        static FAKE: RefCell<Option<Fake>> = const { RefCell::new(None) };
        static CALLS: RefCell<Vec<Vec<String>>> = const { RefCell::new(Vec::new()) };
    }

    /// From now on this test's programs are answered by `f`, and its waits take no time.
    pub(crate) fn fake(f: impl FnMut(&[String]) -> Result<Output> + 'static) {
        FAKE.with(|slot| *slot.borrow_mut() = Some(Box::new(f)));
        CALLS.with(|calls| calls.borrow_mut().clear());
    }

    pub(crate) fn calls() -> Vec<Vec<String>> {
        CALLS.with(|calls| calls.borrow().clone())
    }

    pub(super) fn faked() -> bool {
        FAKE.with(|slot| slot.borrow().is_some())
    }

    pub(super) fn answer(args: &[String]) -> Option<Result<Output>> {
        FAKE.with(|slot| {
            let mut slot = slot.borrow_mut();
            let f = slot.as_mut()?;
            CALLS.with(|calls| calls.borrow_mut().push(args.to_vec()));
            Some(f(args))
        })
    }

    #[test]
    fn programs_answer_fail_and_time_out() {
        let sh = |script: &str, timeout| {
            run_with(&words(&["sh", "-c", script]), Options { timeout, input: Some("in"), ..Default::default() })
        };
        let done = sh("cat; echo no >&2; exit 3", None).unwrap();
        assert_eq!((done.code, done.out.as_str(), done.detail().as_deref()), (3, "in", Some("no")));
        assert!(sh("exec sleep 5", Some(0.1)).unwrap_err().contains("timed out after 0.1 seconds"));
        assert_eq!(run(&["/nope/x"]).unwrap_err(), "[Errno 2] No such file or directory: '/nope/x'");
    }

    #[test]
    fn values_are_written_as_before() {
        assert_eq!([short(8.0), short(0.25), short(33.333333), short(1234567.0)], ["8", "0.25", "33.3333", "1234567"]);
        assert_eq!(dumps(&serde_json::json!({"a": [1, "b"]})), r#"{"a": [1, "b"]}"#);
        assert_eq!([rounded(30.0 + 160.7 / 2.0, 1), rounded(2.675, 2), rounded(0.5, 0)], [110.3, 2.67, 0.0]);
        let v = serde_json::json!({"b": [], "a": {"z": 1, "y": [2.0]}, "type": "x"});
        assert_eq!(
            pretty(&v, &["type", "z"]),
            "{\n \"type\": \"x\",\n \"a\": {\n  \"z\": 1,\n  \"y\": [\n   2.0\n  ]\n },\n \"b\": []\n}"
        );
        assert_eq!(ascii("é😀"), "\\u00e9\\ud83d\\ude00");
        let mut sha = Sha256::new();
        sha.update(b"abc");
        assert_eq!(sha.hex(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
