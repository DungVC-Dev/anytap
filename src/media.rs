//! What the Simulator and the iPhone engines share: videos at review quality, one final video per task, and the
//! AVFoundation helpers compiled once.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::phone::Result;

pub const VIDEO_SUFFIXES: [&str; 3] = [".mp4", ".mov", ".m4v"];
const SHRINK: &str = include_str!("../engines/helpers/shrink.swift");

unsafe extern "C" {
    fn CC_SHA1(data: *const u8, len: u32, digest: *mut u8) -> *mut u8;
    fn CC_SHA256(data: *const u8, len: u32, digest: *mut u8) -> *mut u8;
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha1(data: &[u8]) -> String {
    let mut digest = [0; 20];
    // SAFETY: CommonCrypto reads `len` bytes of `data` and writes the 20 of a SHA-1.
    unsafe { CC_SHA1(data.as_ptr(), data.len() as u32, digest.as_mut_ptr()) };
    hex(&digest)
}

pub fn sha256(data: &[u8]) -> String {
    let mut digest = [0; 32];
    // SAFETY: as above, 32 bytes.
    unsafe { CC_SHA256(data.as_ptr(), data.len() as u32, digest.as_mut_ptr()) };
    hex(&digest)
}

/// Runs `command`; past `wait` it is killed, which is an error.
pub fn run_for(command: &mut Command, wait: Duration) -> Result<Output> {
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }
    let name = command.get_program().to_string_lossy().into_owned();
    let spawned = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = spawned.map_err(|e| format!("{name}: {e}"))?;
    let out = child.stdout.take().map(drain);
    let err = child.stderr.take().map(drain);
    let until = Instant::now() + wait;
    let status = loop {
        match child.try_wait().map_err(|e| format!("{name}: {e}"))? {
            Some(status) => break status,
            None if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} took over {} s", wait.as_secs()));
            }
        }
    };
    let read = |t: Option<std::thread::JoinHandle<Vec<u8>>>| t.and_then(|t| t.join().ok()).unwrap_or_default();
    Ok(Output { status, stdout: read(out), stderr: read(err) })
}

/// The command that runs a Swift helper: compiled once per source, or interpreted if it does not compile.
pub fn helper_command(source: &str, name: &str) -> Result<Vec<String>> {
    helper_in(&crate::cli::home().join("Library/Caches/anytap/helpers"), source, name)
}

fn helper_in(dir: &Path, source: &str, name: &str) -> Result<Vec<String>> {
    let binary = dir.join(format!("{name}-{}", &sha1(source.as_bytes())[..12]));
    let path = |p: &Path| p.to_string_lossy().into_owned();
    if binary.exists() {
        return Ok(vec![path(&binary)]);
    }
    let script = PathBuf::from(format!("{}.swift", binary.display()));
    let written = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&script, source));
    written.map_err(|e| format!("{}: {e}", script.display()))?;
    let compiled = run_for(Command::new("swiftc").arg("-O").arg(&script).arg("-o").arg(&binary), Duration::from_secs(300))?;
    Ok(if compiled.status.success() { vec![path(&binary)] } else { vec!["swift".into(), path(&script)] })
}

fn moved(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to).or_else(|_| {
        // Another disk.
        std::fs::copy(from, to)?;
        std::fs::remove_file(from)
    })
}

/// Moves `source` to `target` (or keeps it in place), encoded again at review quality; what cannot be encoded, or
/// comes out no smaller, stays as it was recorded. `None` without a source. FAST_VIDEO_LONG_SIDE=0 encodes nothing.
pub fn shrink_video(source: &Path, target: Option<&Path>) -> Option<PathBuf> {
    let number = |name: &str, default: i64| std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default);
    // A 17 s recording goes from 20 MB to about 1.4 MB.
    let (long_side, kbps) = (number("FAST_VIDEO_LONG_SIDE", 960), number("FAST_VIDEO_KBPS", 800));
    shrink(source, target, |encoded| {
        let Some(helper) = (long_side > 0).then(|| helper_command(SHRINK, "shrink")).and_then(|h| h.ok()) else { return false };
        let mut command = Command::new(&helper[0]);
        command.args(&helper[1..]).arg(source).arg(encoded).arg(long_side.to_string()).arg(kbps.to_string());
        run_for(&mut command, Duration::from_secs(600)).is_ok_and(|o| o.status.success())
    })
}

fn shrink(source: &Path, target: Option<&Path>, encode: impl FnOnce(&Path) -> bool) -> Option<PathBuf> {
    if !source.exists() {
        return None;
    }
    let target = target.unwrap_or(source);
    let encoded = target.with_file_name(format!(".{}.review.mp4", target.file_stem()?.to_string_lossy()));
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    if encode(&encoded) && (1..size(source)).contains(&size(&encoded)) && std::fs::rename(&encoded, target).is_ok() {
        if source != target {
            let _ = std::fs::remove_file(source);
        }
        return Some(target.to_owned());
    }
    let _ = std::fs::remove_file(&encoded);
    if source != target && moved(source, target).is_err() {
        return Some(source.to_owned());
    }
    Some(target.to_owned())
}

/// Keeps one final video per task (and session); a failed run keeps only its own.
pub fn publish_video(task_dir: &Path, video: &Path, passed: bool, session: &str) -> Option<PathBuf> {
    if !video.exists() {
        return None;
    }
    for run in std::fs::read_dir(task_dir).into_iter().flatten().flatten() {
        let old = run.path().join("run.mp4");
        if old != video {
            let _ = std::fs::remove_file(old);
        }
    }
    if !passed {
        return Some(video.to_owned());
    }
    let last = task_dir.join(if session.is_empty() { "final.mp4".into() } else { format!("final-{session}.mp4") });
    Some(if moved(video, &last).is_ok() { last } else { video.to_owned() })
}

/// Deletes the runs and final videos not touched for `keep_days`, and the task folders left empty: how many.
pub fn prune_artifacts(root: &Path, keep_days: f64) -> usize {
    if keep_days.is_nan() || keep_days <= 0.0 {
        return 0;
    }
    let mut removed = 0;
    let inside = |dir: &Path| -> Vec<PathBuf> { std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect() };
    for task in inside(root).iter().filter(|t| t.is_dir()) {
        for entry in inside(task) {
            let touched = std::fs::metadata(&entry).and_then(|m| m.modified()).ok();
            let age = touched.and_then(|t| SystemTime::now().duration_since(t).ok());
            if age.is_none_or(|a| a.as_secs_f64() <= keep_days * 86400.0) || (entry.is_dir() && entry.is_symlink()) {
                continue;
            }
            let gone = if entry.is_dir() { std::fs::remove_dir_all(&entry) } else { std::fs::remove_file(&entry) };
            removed += usize::from(gone.is_ok());
        }
        // Only an empty one goes.
        let _ = std::fs::remove_dir(task);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{Scratch, matching};

    fn scratch() -> Scratch {
        Scratch::new(&std::env::temp_dir(), "anytap-media").unwrap()
    }

    fn file(path: &Path, size: usize) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'r'; size]).unwrap();
        path.to_owned()
    }

    #[test]
    fn digests_are_the_known_ones() {
        assert_eq!(sha1(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sha256(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn a_command_that_hangs_is_killed() {
        assert!(run_for(Command::new("sleep").arg("20"), Duration::from_millis(50)).is_err());
        assert_eq!(run_for(Command::new("echo").arg("x"), Duration::from_secs(5)).unwrap().stdout, b"x\n");
    }

    #[test]
    fn only_a_smaller_encode_replaces_the_recording() {
        for (works, size, left) in [(true, 100, 100), (true, 5000, 1000), (true, 0, 1000), (false, 100, 1000)] {
            let dir = scratch();
            let (source, target) = (file(&dir.0.join("Screen Recording.mp4"), 1000), dir.0.join("run.mp4"));
            let encode = |out: &Path| {
                file(out, size);
                works
            };
            assert_eq!(shrink(&source, Some(&target), encode), Some(target.clone()));
            assert_eq!(std::fs::metadata(&target).unwrap().len(), left);
            assert_eq!(matching(&dir.0, "", ""), [target]);
        }
        let dir = scratch();
        let video = file(&dir.0.join("run.mp4"), 1000);
        assert_eq!(shrink(&video, None, |_| false), Some(video.clone()));
        assert!(video.exists());
        assert_eq!(shrink(&dir.0.join("no.mp4"), None, |_| true), None);
    }

    #[test]
    fn a_task_keeps_one_final_video() {
        let dir = scratch();
        let old = file(&dir.0.join("1/run.mp4"), 1);
        let new = file(&dir.0.join("2/run.mp4"), 2);
        assert_eq!(publish_video(&dir.0, &new, false, "qa"), Some(new.clone()));
        assert!(!old.exists() && new.exists());
        assert_eq!(publish_video(&dir.0, &new, true, "qa"), Some(dir.0.join("final-qa.mp4")));
        assert!(!new.exists());
        assert_eq!(publish_video(&dir.0, &new, true, ""), None);
    }

    #[test]
    fn old_runs_go() {
        let dir = scratch();
        let old = |path: PathBuf| {
            let f = std::fs::File::open(path).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(4 * 86400)).unwrap();
        };
        let run = file(&dir.0.join("a/r1/metrics.json"), 1);
        let last = file(&dir.0.join("b/final.mp4"), 1);
        let new = file(&dir.0.join("a/r2/metrics.json"), 1);
        old(run.parent().unwrap().to_owned());
        old(last.clone());
        assert_eq!(prune_artifacts(&dir.0, 0.0), 0);
        assert_eq!(prune_artifacts(&dir.0, 3.0), 2);
        assert!(!run.exists() && !last.parent().unwrap().exists() && new.exists());
    }

    #[test]
    fn a_helper_is_compiled_once() {
        let dir = scratch();
        let binary = dir.0.join(format!("x-{}", &sha1(b"print(1)")[..12]));
        std::fs::write(&binary, "").unwrap();
        assert_eq!(helper_in(&dir.0, "print(1)", "x").unwrap(), [binary.to_string_lossy()]);
    }
}
