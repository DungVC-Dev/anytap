//! `anytap`: UI tests on iPhones (iOS 26 or later over USB; older ones through the runner, with Xcode) and Android phones and emulators (over adb), with
//! nothing built, signed or installed on them. `anytap help` lists the commands (cli.rs).
//!
//! `anytap serve --udid <id> --socket <path>` is the helper the commands start for each phone: it answers one
//! JSON line with one, on a socket only its owner can open, and ends after `--idle` seconds without one.

mod amplitude;
mod adb;
mod auto;
mod android;
mod carplay;
mod clean;
mod cli;
mod evidence;
mod flow;
mod guard;
mod ios;
mod media;
mod options;
mod phone;
mod report;
mod review;
mod runner;
mod screen;
mod sim;
mod simulator;
mod tools;
mod uimap;
mod update;

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};

use flow::Runner;
use phone::{Phone, Platform};

struct Options {
    udid: String,
    socket: String,
    idle: Duration,
    platform: Platform,
}

fn options(args: &[String]) -> Result<Options, String> {
    let get = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    Ok(Options {
        udid: get("--udid").ok_or("--udid is missing")?,
        socket: get("--socket").ok_or("--socket is missing")?,
        idle: Duration::from_secs(get("--idle").and_then(|v| v.parse().ok()).unwrap_or(300)),
        platform: match args {
            _ if args.iter().any(|a| a == "--android") => Platform::Android,
            _ if args.iter().any(|a| a == "--simulator") => Platform::Simulator,
            _ => Platform::Ios,
        },
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = rustls::crypto::ring::default_provider().install_default();
    ictl_l10n::set(ictl_l10n::Lang::En);
    if args.first().is_some_and(|a| a == "serve") && args.iter().any(|a| a == "--socket") {
        if let Err(e) = options(&args).and_then(|o| block_on(serve(o))) {
            eprintln!("NATIVE_FAILED {e}");
            std::process::exit(1);
        }
        return;
    }
    let code = cli::run(&args).unwrap_or_else(|e| {
        // Codex says so to what it runs.
        let boxed = std::env::var_os("CODEX_SANDBOX").is_some();
        let hint = if boxed { " (the sandbox keeps anytap from the phones: ask to run this command outside it)" } else { "" };
        eprintln!("FAIL error={e}{hint}");
        1
    });
    update::look();
    std::process::exit(code);
}

/// Waits for `work`.
pub fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().expect("a tokio runtime").block_on(work)
}

async fn serve(o: Options) -> Result<(), String> {
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        STOPPING.store(true, Ordering::Relaxed);
        // The request under way ends by itself, between two steps: cut in the middle of opening a touch
        // session, it would leave the iPhone's screen stream open. One that is stuck is not waited for.
        tokio::time::sleep(Duration::from_secs(20)).await;
        std::process::exit(1);
    });
    let mut runner = Runner::new(Phone::open(&o.udid, o.platform).await?);
    // The caller made sure no live server has this path.
    let _ = std::fs::remove_file(&o.socket);
    let listener = match UnixListener::bind(&o.socket) {
        Ok(l) => l,
        Err(e) => {
            runner.phone.close().await;
            return Err(format!("cannot listen on {}: {e}", o.socket));
        }
    };
    let _ = std::fs::set_permissions(&o.socket, std::fs::Permissions::from_mode(0o600));
    println!("SERVING");
    requests(&listener, &mut runner, o.idle).await;
    runner.phone.close().await;
    let _ = std::fs::remove_file(&o.socket);
    Ok(())
}

static STOPPING: AtomicBool = AtomicBool::new(false);

/// A signal asked the server to end.
pub fn stopping() -> bool {
    STOPPING.load(Ordering::Relaxed)
}

/// One request at a time, until `stop`, `lock`, a signal or an idle `idle`.
async fn requests(listener: &UnixListener, runner: &mut Runner, idle: Duration) {
    let mut since = Instant::now();
    while !stopping() && since.elapsed() < idle {
        let Ok(accepted) = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await else {
            runner.phone.keep_awake().await;
            continue;
        };
        let Ok((stream, _)) = accepted else { return };
        if answer(stream, runner).await {
            return;
        }
        since = Instant::now();
    }
}

async fn answer(stream: UnixStream, runner: &mut Runner) -> bool {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    let got = tokio::time::timeout(Duration::from_secs(5), BufReader::new(read).read_line(&mut line)).await;
    if !matches!(got, Ok(Ok(n)) if n > 0) {
        return false;
    }
    let (response, stop) = match serde_json::from_str::<Value>(&line) {
        Ok(request) => runner.handle(&request).await,
        Err(_) => (json!({"status": "fail", "error": "the request is not JSON"}), false),
    };
    let _ = write.write_all(format!("{response}\n").as_bytes()).await;
    let _ = write.shutdown().await;
    stop
}
