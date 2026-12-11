//! Contact sheets of recorded runs, to judge each case against what it expects. A sheet has a frame at the end of
//! each step and one every `--interval` seconds where the picture changed; `review-notes-<session>.json` has an
//! entry per case, for the verdict. `--combined` checks one video joined from several. AVFoundation takes the
//! frames, through a Swift helper.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use image::{Rgb, RgbImage, imageops};
use serde_json::{Map, Value, json};

use crate::evidence::{Pen, failed, open, save};
use crate::media::{helper_command, run_for};
use crate::options::{self, Options, Scratch, link, resolved};
use crate::phone::Result;

const FRAMES: &str = include_str!("../engines/helpers/frames.swift");
/// Claude counts about one token per 750 pixels.
const PIXELS_PER_TOKEN: u32 = 750;
const HEADER_HEIGHT: u32 = 96;
const LABEL_HEIGHT: u32 = 26;
const WAIT: Duration = Duration::from_secs(600);

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn cut(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}

fn read(path: &Path) -> Result<Value> {
    serde_json::from_slice(&std::fs::read(path).map_err(|e| failed(path, e))?).map_err(|e| failed(path, e))
}

/// JSON one space deep.
fn write(path: &Path, value: &Value) -> Result<()> {
    let text = format!("{value:#}");
    let shallow = |l: &str| format!("{}\n", &l[(l.len() - l.trim_start().len()) / 2..]);
    std::fs::write(path, text.lines().map(shallow).collect::<String>()).map_err(|e| failed(path, e))
}

/// A recorded run, the latest of its case on its device.
struct Run {
    metrics: Value,
    task: String,
    /// The start of the Simulator's or iPhone's id.
    device: String,
    folder: String,
}

fn load_runs(root: &Path, session: &str) -> Result<Vec<Run>> {
    let mut runs: Vec<Run> = Vec::new();
    for path in options::metrics(root) {
        let metrics = read(&path)?;
        if metrics["session"] != session || text(&metrics, "video").is_empty() {
            continue;
        }
        let device = ["simulator", "udid"].into_iter().map(|k| text(&metrics, k)).find(|d| !d.is_empty()).unwrap_or("device");
        let device = cut(device, 8);
        let folder = path.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned();
        let run = Run { task: metrics["task"].as_str().ok_or(failed(&path, "no task"))?.into(), device, folder, metrics };
        match runs.iter_mut().find(|r| r.task == run.task && r.device == run.device) {
            Some(old) if run.folder > old.folder => *old = run,
            Some(_) => {}
            None => runs.push(run),
        }
    }
    runs.sort_by(|a, b| (&a.task, &a.device).cmp(&(&b.task, &b.device)));
    Ok(runs)
}

fn tenth(seconds: f64) -> String {
    format!("{seconds:.1}")
}

/// The times to look at and the step that ends there, if one does.
fn frame_times(run: &Value, interval: f64) -> Vec<(f64, String)> {
    let empty = Map::new();
    let steps = run["steps_seconds"].as_object().unwrap_or(&empty);
    let seconds = |v: Option<&Value>| v.and_then(Value::as_f64).unwrap_or(0.0);
    let start = seconds(steps.get("prepare")) + seconds(steps.get("fresh_install"));
    let labels = run["step_labels"].as_array().into_iter().flatten().filter(|e| e.get("at").is_some());
    // Measured against the recording; the sum of the steps drifts.
    let mut ends: Vec<(f64, String)> = labels.map(|e| (seconds(e.get("at")), text(e, "step").to_owned())).collect();
    if ends.is_empty() {
        let mut clock = 0.0;
        for (name, took) in steps.iter().filter(|(n, _)| !["prepare", "fresh_install"].contains(&n.as_str())) {
            clock += seconds(Some(took));
            ends.push((clock, name.clone()));
        }
    }
    let total = seconds(run.get("total_seconds")) - start;
    let mut grid = 0.0;
    while grid < total {
        ends.push((grid, String::new()));
        grid += interval;
    }
    let mut merged: BTreeMap<i64, (f64, String)> = BTreeMap::new();
    for (at, label) in ends {
        let at: f64 = tenth(at.max(0.0)).parse().unwrap_or(0.0);
        let known = merged.entry((at * 10.0).round() as i64).or_insert((at, String::new()));
        if known.1.is_empty() || (!label.is_empty() && label < known.1) {
            known.1 = label;
        }
    }
    merged.into_values().collect()
}

/// Brightness, as Pillow's "L".
fn grey(picture: &RgbImage) -> image::GrayImage {
    image::GrayImage::from_fn(picture.width(), picture.height(), |x, y| {
        let [r, g, b] = picture.get_pixel(x, y).0.map(u32::from);
        image::Luma([((r * 19595 + g * 38470 + b * 7471 + 0x8000) >> 16) as u8])
    })
}

/// The share of pixels whose brightness changed.
fn change_ratio(first: &RgbImage, second: &RgbImage) -> f64 {
    let (a, mut b) = (grey(first), grey(second));
    if a.dimensions() != b.dimensions() {
        b = imageops::resize(&b, a.width(), a.height(), imageops::FilterType::CatmullRom);
    }
    let changed = a.pixels().zip(b.pixels()).filter(|(p, q)| p.0[0].abs_diff(q.0[0]) > 24).count();
    changed as f64 / f64::from(a.width() * a.height())
}

struct Frame {
    /// Its time, as the helper names the file.
    at: String,
    label: String,
    picture: RgbImage,
}

/// A step's frame stays; one in between only if the picture changed.
fn select_frames(frames: Vec<Frame>, threshold: f64) -> Vec<Frame> {
    let mut kept: Vec<Frame> = Vec::new();
    for f in frames {
        let still = kept.last().is_some_and(|last| change_ratio(&last.picture, &f.picture) < threshold);
        if threshold <= 0.0 || !f.label.is_empty() || !still {
            kept.push(f);
        }
    }
    kept
}

/// The frames of `video` at `times`, those it has.
fn extract(video: &Path, times: &[(f64, String)], helper: &[String], out: &Path) -> Result<Vec<Frame>> {
    let mut command = Command::new(&helper[0]);
    command.args(&helper[1..]).arg(video).arg(out).args(times.iter().map(|(at, _)| tenth(*at)));
    run_for(&mut command, WAIT)?;
    let mut frames = Vec::new();
    for (at, label) in times {
        let path = out.join(format!("{}.png", tenth(*at)));
        if path.exists() {
            frames.push(Frame { at: tenth(*at), label: label.clone(), picture: open(&path)? });
        }
    }
    Ok(frames)
}

fn durations(videos: &[PathBuf], helper: &[String]) -> Result<Vec<f64>> {
    let out = run_for(Command::new(&helper[0]).args(&helper[1..]).arg("duration").args(videos), WAIT)?;
    let values: Vec<f64> = String::from_utf8_lossy(&out.stdout).split_whitespace().filter_map(|w| w.parse().ok()).collect();
    if values.len() != videos.len() {
        return Err(format!("could not read durations: {}", cut(String::from_utf8_lossy(&out.stderr).trim(), 300)));
    }
    Ok(values)
}

/// Lines of at most `width` characters, broken between words.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let letters: Vec<char> = word.chars().collect();
        // Only a word longer than a line is cut.
        for piece in letters.chunks(width) {
            let line = lines.last_mut().expect("a line");
            let used = line.chars().count();
            if used > 0 && used + 1 + piece.len() > width {
                lines.push(piece.iter().collect());
            } else {
                if used > 0 {
                    line.push(' ');
                }
                line.extend(piece);
            }
        }
    }
    lines
}

/// Draws the sheet: about how many tokens it costs.
fn contact_sheet(frames: &[Frame], columns: usize, path: &Path, header: &str) -> Result<u32> {
    let (width, height) = frames.first().ok_or("no frames")?.picture.dimensions();
    let columns = columns.clamp(1, frames.len());
    let rows = frames.len().div_ceil(columns) as u32;
    let top = if header.is_empty() { 0 } else { HEADER_HEIGHT };
    let pen = Pen::new()?;
    let mut sheet = RgbImage::from_pixel(width * columns as u32, top + (height + LABEL_HEIGHT) * rows, Rgb([255, 255, 255]));
    if top > 0 {
        let bar = RgbImage::from_pixel(sheet.width(), top, Rgb([24, 28, 36]));
        imageops::replace(&mut sheet, &bar, 0, 0);
        for (i, line) in wrapped(header, (sheet.width() as usize / 10).max(20)).iter().take(4).enumerate() {
            pen.write(&mut sheet, (8, 6 + i as u32 * 21), line, 17.0, 255);
        }
    }
    for (i, f) in frames.iter().enumerate() {
        let x = (i % columns) as u32 * width;
        let y = top + (i / columns) as u32 * (height + LABEL_HEIGHT);
        imageops::replace(&mut sheet, &f.picture, i64::from(x), i64::from(y + LABEL_HEIGHT));
        pen.write(&mut sheet, (x + 4, y + 3), format!("{}s {}", f.at, f.label).trim(), 16.0, 0);
    }
    save(&sheet, path)?;
    Ok((sheet.width() * sheet.height()).div_ceil(PIXELS_PER_TOKEN))
}

/// A line per step: `01_tap @3.2s: Title · Button`.
fn label_lines(steps: &[Value], width: usize) -> Vec<String> {
    let line = |entry: &Value| {
        let labels: Vec<&str> = entry["labels"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let labels = if labels.is_empty() { "(no labels)".into() } else { labels.join(" · ") };
        let at = entry["at"].as_f64().unwrap_or(0.0);
        let line = format!("{} @{at:.1}s: {labels}", entry["step"].as_str().unwrap_or("?"));
        if line.chars().count() <= width { line } else { cut(&line, width - 1) + "…" }
    };
    steps.iter().map(line).collect()
}

/// Adds the cases to the notes; verdicts already written stay. All the notes.
fn merge_notes(path: &Path, entries: Vec<(String, Value)>) -> Result<Value> {
    let mut notes = if path.exists() { read(path)? } else { json!({}) };
    let known = notes.as_object_mut().ok_or(failed(path, "not the notes of a review"))?;
    for (key, mut entry) in entries {
        let old = known.get(&key).cloned().unwrap_or_default();
        entry["verdict"] = old["verdict"].clone();
        entry["note"] = old.get("note").cloned().unwrap_or(json!(""));
        known.insert(key, entry);
    }
    write(path, &notes)?;
    Ok(notes)
}

/// Where each title and clip is in the joined video.
fn combined_timeline(items: &[Value], clips: &[f64], title_seconds: f64) -> Vec<Value> {
    let round = |v: f64| format!("{v:.2}").parse::<f64>().unwrap_or(v);
    let mut clock = 0.0;
    let mut timeline = Vec::new();
    for (item, seconds) in items.iter().zip(clips) {
        let stem = Path::new(text(item, "path")).file_stem().unwrap_or_default().to_string_lossy();
        timeline.push(json!({
            "title": item["title"].as_str().unwrap_or(&stem),
            "title_at": round(clock + title_seconds / 2.0),
            "clip_start": round(clock + title_seconds),
            "clip_end_at": round(clock + title_seconds + (seconds - 0.8).max(0.0)),
            "seconds": seconds,
        }));
        clock += title_seconds + seconds;
    }
    timeline
}

struct Settings {
    interval: f64,
    threshold: f64,
    columns: usize,
    title_seconds: f64,
    tolerance: f64,
}

fn made(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| failed(dir, e))
}

fn review_session(root: &Path, session: &str, out: Option<&str>, s: &Settings) -> Result<i32> {
    let helper = helper_command(FRAMES, "frames")?;
    let root = resolved(root);
    let out = resolved(&out.map_or_else(|| root.join(format!("review-{session}")), PathBuf::from));
    made(&out)?;
    let runs = load_runs(&root, session)?;
    if runs.is_empty() {
        eprintln!("no recorded runs for session {session} under {}", root.display());
        return Ok(1);
    }
    let mut entries: Vec<(String, Value)> = Vec::new();
    for Run { metrics: run, task, device, .. } in &runs {
        let video = Path::new(text(run, "video"));
        if !video.exists() {
            continue;
        }
        let raw = Scratch::new(&std::env::temp_dir(), "anytap-review")?;
        let found = extract(video, &frame_times(run, s.interval), &helper, &raw.0)?;
        let all = found.len();
        let frames = select_frames(found, s.threshold);
        if frames.is_empty() {
            println!("SKIP {task}: no frames extracted from {}", video.display());
            continue;
        }
        let sheet = out.join(format!("{task}-{device}.png"));
        let (status, expect) = (text(run, "status"), text(run, "expect"));
        let expected = if expect.is_empty() { "(flow has no expect)" } else { expect };
        let tokens = contact_sheet(&frames, s.columns, &sheet, &format!("{task} · {} · expect: {expected}", status.to_uppercase()))?;
        let mut entry = json!({"simulator": device, "status": status, "expect": expect, "sheet": sheet, "video": video});
        let steps = run["step_labels"].as_array().map_or(&[][..], Vec::as_slice);
        if !steps.is_empty() {
            entry["step_labels"] = json!(steps);
        }
        entries.push((task.clone(), entry));
        println!("SHEET task={task} sim={device} frames={}/{all} tokens≈{tokens} status={status} path={}", frames.len(), link(&sheet));
        for line in label_lines(steps, 160) {
            println!("  {line}");
        }
    }
    let path = out.join(format!("review-notes-{session}.json"));
    let notes = merge_notes(&path, entries)?;
    let pending = notes.as_object().into_iter().flatten().filter(|(_, n)| text(n, "verdict").is_empty()).count();
    println!("NOTES {} pending={pending}", link(&path));
    println!("REVIEW_DIR {}", link(&out));
    Ok(0)
}

fn review_combined(video: &Path, manifest: &Path, out: Option<&str>, s: &Settings) -> Result<i32> {
    let helper = helper_command(FRAMES, "frames")?;
    let video = resolved(video);
    let items = read(manifest)?;
    let items = items.as_array().ok_or(failed(manifest, "not a list"))?;
    let beside = || video.with_file_name(format!("review-{}", video.file_stem().unwrap_or_default().to_string_lossy()));
    let out = resolved(&out.map_or_else(beside, PathBuf::from));
    made(&out)?;
    let clips: Vec<PathBuf> = items.iter().map(|i| PathBuf::from(text(i, "path"))).collect();
    let clips = durations(&clips, &helper)?;
    let actual = durations(std::slice::from_ref(&video), &helper)?[0];
    let timeline = combined_timeline(items, &clips, s.title_seconds);
    let name = video.file_name().unwrap_or_default().to_string_lossy();
    for (kind, key) in [("titles", "title_at"), ("ends", "clip_end_at")] {
        let time = |e: &Value| e[key].as_f64().unwrap_or(0.0);
        let label = |(i, e): (usize, &Value)| (tenth(time(e)), cut(&format!("{:02} {}", i + 1, text(e, "title")), 40));
        let labels: HashMap<String, String> = timeline.iter().enumerate().map(label).collect();
        let times: Vec<(f64, String)> = timeline.iter().map(|e| (time(e), labels[&tenth(time(e))].clone())).collect();
        let raw = Scratch::new(&std::env::temp_dir(), "anytap-review")?;
        let frames = extract(&video, &times, &helper, &raw.0)?;
        if frames.is_empty() {
            println!("SKIP {kind}: no frames extracted");
            continue;
        }
        let sheet = out.join(format!("combined-{kind}.png"));
        let tokens = contact_sheet(&frames, s.columns, &sheet, &format!("{name} · {kind} · {} items", items.len()))?;
        println!("SHEET kind={kind} frames={}/{} tokens≈{tokens} path={}", frames.len(), timeline.len(), link(&sheet));
    }
    write(&out.join("combined-timeline.json"), &json!(timeline))?;
    let expected: f64 = clips.iter().map(|c| s.title_seconds + c).sum();
    let delta = actual - expected;
    let good = delta.abs() <= s.tolerance;
    let verdict = if good { "OK" } else { "MISMATCH" };
    println!("COMBINED items={} expected={expected:.2}s actual={actual:.2}s delta={delta:+.2}s {verdict}", items.len());
    println!("REVIEW_DIR {}", link(&out));
    Ok(if good { 0 } else { 2 })
}

const HELP: &str = "usage: anytap review [-h] [--root ROOT] [--session SESSION] [--out OUT] [--interval INTERVAL]
                     [--change-threshold CHANGE_THRESHOLD] [--columns COLUMNS]
                     [--combined COMBINED] [--manifest MANIFEST]
                     [--title-seconds TITLE_SECONDS] [--tolerance TOLERANCE]

Build contact sheets from recorded anytap simulator runs.

options:
  -h, --help            show this help message and exit
  --root ROOT           artifacts root (the --artifacts-root of the runs)
  --session SESSION
  --out OUT             where to write the sheets (default <root>/review-<session>)
  --interval INTERVAL   seconds between grid frames
  --change-threshold CHANGE_THRESHOLD
                        drop an interval frame when fewer than this share of pixels changed; 0
                        keeps all
  --columns COLUMNS
  --combined COMBINED   a concatenated video to verify against --manifest
  --manifest MANIFEST   JSON list of {path, title, subtitle} the video was built from
  --title-seconds TITLE_SECONDS
                        length of each title card in the combined video
  --tolerance TOLERANCE
                        allowed drift between manifest timeline and file";

pub fn main(args: &[String]) -> Result<i32> {
    let valued = ["--root", "--session", "--out", "--interval", "--change-threshold", "--columns", "--combined", "--manifest", "--title-seconds", "--tolerance"];
    let parsed = options::parse(HELP, args, &valued, &[], 0).and_then(|o| settings(&o).map(|s| (o, s)));
    let (o, s) = match parsed {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    let path = |name: &str| o.get(name).filter(|p| !p.is_empty()).map(Path::new);
    let out = o.get("--out").filter(|p| !p.is_empty());
    if let Some(video) = path("--combined") {
        return match path("--manifest") {
            Some(manifest) => review_combined(video, manifest, out, &s),
            None => Ok(o.wrong("--combined needs --manifest")),
        };
    }
    match (path("--root"), o.get("--session").filter(|n| !n.is_empty())) {
        (Some(root), Some(session)) => review_session(root, session, out, &s),
        _ => Ok(o.wrong("--root and --session are required (or use --combined)")),
    }
}

fn settings(o: &Options) -> std::result::Result<Settings, i32> {
    let s = Settings {
        interval: o.number("--interval", 1.0)?,
        threshold: o.number("--change-threshold", 0.01)?,
        columns: o.number("--columns", 6i64)?.max(1) as usize,
        title_seconds: o.number("--title-seconds", 2.5)?,
        tolerance: o.number("--tolerance", 0.5)?,
    };
    // A grid of zero seconds has no end.
    if s.interval > 0.0 { Ok(s) } else { Err(o.wrong("--interval must be greater than zero")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(at: &str, label: &str, colour: u8) -> Frame {
        Frame { at: at.into(), label: label.into(), picture: RgbImage::from_pixel(40, 80, Rgb([colour; 3])) }
    }

    fn scratch() -> Scratch {
        Scratch::new(&std::env::temp_dir(), "anytap-review-test").unwrap()
    }

    #[test]
    fn still_frames_are_dropped_but_not_a_steps() {
        let frames = || vec![frame("0.0", "", 255), frame("1.0", "", 255), frame("2.0", "02_tap", 255), frame("3.0", "", 0), frame("4.0", "", 0)];
        let kept: Vec<String> = select_frames(frames(), 0.01).into_iter().map(|f| f.at).collect();
        assert_eq!(kept, ["0.0", "2.0", "3.0"]);
        assert_eq!(select_frames(frames(), 0.0).len(), 5);
        let mut half = frame("", "", 255).picture;
        for y in 0..20 {
            for x in 0..40 {
                half.put_pixel(x, y, Rgb([0; 3]));
            }
        }
        assert_eq!(change_ratio(&frame("", "", 255).picture, &half), 0.25);
    }

    #[test]
    fn a_sheet_has_a_header_and_a_price() {
        let dir = scratch();
        let frames: Vec<Frame> = (0..4).map(|i| frame(&format!("{i}.0"), "step", 200)).collect();
        let path = dir.0.join("sheet.png");
        let tokens = contact_sheet(&frames, 3, &path, "case-a · PASS · expect: popup shows").unwrap();
        let sheet = open(&path).unwrap();
        assert_eq!(sheet.dimensions(), (120, HEADER_HEIGHT + (80 + LABEL_HEIGHT) * 2));
        assert_eq!(sheet.get_pixel(2, 2).0, [24, 28, 36]);
        assert_eq!(tokens, (120 * sheet.height()).div_ceil(750));
        assert_eq!(wrapped("a bb ccccc", 4), ["a bb", "cccc", "c"]);
    }

    #[test]
    fn times_are_the_steps_ends_and_a_grid() {
        let of = |run: Value| frame_times(&run, 1.0).into_iter().map(|(t, l)| format!("{t}{l}")).collect::<Vec<_>>();
        let run = json!({"steps_seconds": {"prepare": 0.5, "fresh_install": 1.5, "01_wait": 2.0, "02_tap": 1.0}, "total_seconds": 5.0});
        assert_eq!(of(run), ["0", "1", "201_wait", "302_tap"]);
        let labels = json!([{"step": "01_wait", "at": 2.37, "labels": []}]);
        let run = json!({"steps_seconds": {"prepare": 0.5, "01_wait": 2.0}, "total_seconds": 3.0, "step_labels": labels});
        assert_eq!(of(run), ["0", "1", "2", "2.401_wait"]);
    }

    #[test]
    fn labels_are_a_line_a_step() {
        let steps = json!([{"step": "01_tap", "at": 3.21, "labels": ["Title", "Done"]}, {"step": "02_wait", "at": 4.0, "labels": []}, {"at": 5.0, "labels": ["x".repeat(300)]}]);
        let lines = label_lines(steps.as_array().unwrap(), 60);
        assert_eq!(lines[..2], ["01_tap @3.2s: Title · Done", "02_wait @4.0s: (no labels)"]);
        assert!(lines[2].chars().count() == 60 && lines[2].ends_with('…') && lines[2].starts_with("? @"));
    }

    #[test]
    fn notes_keep_their_verdicts() {
        let dir = scratch();
        let path = dir.0.join("notes.json");
        std::fs::write(&path, json!({"a": {"expect": "old", "verdict": "OK", "note": "seen"}}).to_string()).unwrap();
        merge_notes(&path, vec![("a".into(), json!({"expect": "new"})), ("b".into(), json!({"expect": "popup"}))]).unwrap();
        let notes = read(&path).unwrap();
        assert_eq!(notes["a"], json!({"expect": "new", "verdict": "OK", "note": "seen"}));
        assert_eq!(notes["b"], json!({"expect": "popup", "verdict": null, "note": ""}));
    }

    #[test]
    fn a_session_is_the_latest_run_of_each_case() {
        let dir = scratch();
        let run = |folder: &str, session: &str, extra: Value| {
            let dir = dir.0.join("gating").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            let mut m = json!({"task": "gating", "session": session, "status": "pass", "video": "v.mp4"});
            m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            std::fs::write(dir.join("metrics.json"), m.to_string()).unwrap();
        };
        run("20261013-110324-a", "pr", json!({"udid": "00000000-0000000000000001"}));
        run("20261013-110325-a", "pr", json!({"udid": "00000000-0000000000000001"}));
        run("20261013-110326-a", "other", json!({}));
        run("20261013-110327-a", "pr", json!({"video": null}));
        let runs = load_runs(&dir.0, "pr").unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].device.as_str(), runs[0].folder.as_str()), ("00000000", "20261013-110325-a"));
    }

    #[test]
    fn a_joined_video_has_a_timeline() {
        let items = [json!({"path": "/x/a.mp4", "title": "a"}), json!({"path": "/x/b.mp4"})];
        let t = combined_timeline(&items, &[10.0, 4.0], 2.5);
        assert_eq!(t[0], json!({"title": "a", "title_at": 1.25, "clip_start": 2.5, "clip_end_at": 11.7, "seconds": 10.0}));
        assert_eq!((&t[1]["title"], &t[1]["title_at"], &t[1]["clip_end_at"]), (&json!("b"), &json!(13.75), &json!(18.2)));
    }
}
