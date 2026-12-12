//! Screenshots as evidence for a pull request: one folder per ticket on the Desktop, with a captioned sheet.
//! The folder and `source/sheet.json` are the ones engines/scripts/fast_evidence.py writes for Simulator runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use image::{Rgb, RgbImage, imageops};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::phone::Result;

const SHOT_WIDTH: u32 = 720;
const QUALITY: u8 = 80;
const CAPTURES: [&str; 4] = ["screenshot", "dump", "motion", "pause"];
/// Arial Unicode has the Vietnamese letters Helvetica draws as boxes.
const FONTS: [&str; 3] = [
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/Library/Fonts/Arial Unicode.ttf",
    "/System/Library/Fonts/SFNS.ttf",
];
// Upper case only: the `fix-crash-2` of a branch is not a ticket.
static TICKET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z0-9])([A-Z][A-Z0-9]+-\d+)").expect("a regex"));

fn text<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub(crate) fn failed(path: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", path.display())
}

/// Safe in a file name and in a browser's upload dialog.
pub(crate) fn safe(name: &str) -> String {
    let re = Regex::new(r"[^A-Za-z0-9._@-]+").expect("a regex");
    let name = re.replace_all(name, "-").trim_matches('-').to_owned();
    if name.is_empty() { "case".into() } else { name }
}

fn folder_safe(name: &str) -> String {
    name.replace(['/', ':'], "-").trim().to_owned()
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(root).args(args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn tickets_in(branch: &str) -> Option<String> {
    let mut keys: Vec<&str> = Vec::new();
    for m in TICKET.captures_iter(branch) {
        let key = m.get(1).expect("a group").as_str();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    (!keys.is_empty()).then(|| keys.join(" "))
}

pub(crate) struct Folder {
    pub(crate) path: PathBuf,
    project: String,
    ticket: String,
}

/// Where the runs of this checkout go; `None` without a ticket.
pub(crate) fn folder(root: &Path, evidence: &Map<String, Value>) -> Option<Folder> {
    let named = text(evidence, "ticket").map(str::to_owned).or_else(|| variable("ANYTAP_EVIDENCE_TICKET"));
    let ticket = match named {
        Some(t) => t,
        None => match git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?.as_str() {
            "HEAD" => String::from_utf8(Command::new("date").arg("+%F").output().ok()?.stdout).ok()?.trim().to_owned(),
            branch => tickets_in(branch).unwrap_or_else(|| safe(branch)),
        },
    };
    let file_name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let project = text(evidence, "project").map(str::to_owned).or_else(|| variable("ANYTAP_EVIDENCE_PROJECT")).or_else(|| {
        // The main checkout's name, also in a worktree.
        let common = git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        let common = common.map(PathBuf::from).filter(|c| c.ends_with(".git"));
        common.and_then(|c| file_name(c.parent()?))
    });
    let project = project.or_else(|| file_name(root)).unwrap_or_default();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let top = variable("ANYTAP_EVIDENCE_DIR").map_or_else(|| home.join("Desktop"), PathBuf::from);
    Some(Folder { path: top.join(folder_safe(&format!("{project} {ticket}"))), project, ticket })
}

/// The step that checks the result: the one marked `"outcome": true`, else the last that can fail.
fn outcome(actions: &[Value]) -> usize {
    let marked = actions.iter().position(|a| a["outcome"] == true);
    let checks = actions.iter().rposition(|a| !CAPTURES.contains(&a["type"].as_str().unwrap_or_default()));
    marked.or(checks).map_or(actions.len(), |i| i + 1)
}

/// A pass; or a "before" run that failed where the bug shows, and not on the way there.
pub(crate) fn counts(passed: bool, before: bool, step: &str, actions: &[Value]) -> bool {
    let at = step.split('_').next().and_then(|n| n.parse::<usize>().ok());
    passed || (before && at.is_some_and(|n| n >= outcome(actions)))
}

pub struct Run<'a> {
    pub spec: &'a Value,
    pub root: &'a Path,
    pub task: &'a str,
    pub device: &'a str,
    pub before: bool,
    pub passed: bool,
    pub step: &'a str,
    /// The screenshots the run saved.
    pub shots: &'a [PathBuf],
    pub video: Option<&'a Path>,
}

pub struct Filed {
    pub dir: PathBuf,
    /// Each shot's name and file.
    pub shots: BTreeMap<String, String>,
    pub clip: Option<PathBuf>,
}

/// Files a run, if it is evidence.
pub fn file(run: &Run) -> Result<Option<Filed>> {
    let empty = Map::new();
    let evidence = match run.spec.get("evidence") {
        Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Object(m)) => m,
        _ => &empty,
    };
    if variable("ANYTAP_EVIDENCE").as_deref() == Some("0") {
        return Ok(None);
    }
    let before = run.before || text(evidence, "role") == Some("before");
    let none = Vec::new();
    let actions = run.spec["actions"].as_array().unwrap_or(&none);
    if !counts(run.passed, before, run.step, actions) {
        return Ok(None);
    }
    let Some(f) = folder(run.root, evidence) else { return Ok(None) };
    let wanted: Vec<&str> = evidence.get("shots").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let mut shots: Vec<(String, &PathBuf)> = run
        .shots
        .iter()
        .map(|p| (p.file_stem().unwrap_or_default().to_string_lossy().into_owned(), p))
        .filter(|(n, _)| wanted.is_empty() || wanted.contains(&n.as_str()))
        .collect();
    shots.sort_by_key(|(n, _)| wanted.iter().position(|w| w == n));
    let video = run.video.filter(|v| v.is_file());
    if shots.is_empty() && video.is_none() {
        return Ok(None);
    }
    let role = if before { "before" } else { "after" };
    let case = safe(text(evidence, "case").unwrap_or(&format!("{}-{}", run.task, run.device)));
    let label = text(evidence, "label").map_or_else(|| format!("{} · {}", run.task, run.device), str::to_owned);
    let label = if before { format!("{label} · before") } else { label };
    let caption = if before { text(evidence, "before_caption") } else { text(evidence, "caption").or(run.spec["expect"].as_str()) };
    let source = f.path.join("source");
    std::fs::create_dir_all(source.join("shots").join(&case)).map_err(|e| failed(&source, e))?;
    // Two runs may file into one ticket at once.
    let lock = std::fs::File::create(source.join(".lock")).map_err(|e| failed(&source, e))?;
    lock.lock().map_err(|e| failed(&source, e))?;
    let (mut stored, mut cells) = (BTreeMap::new(), Vec::new());
    for (name, path) in &shots {
        let relative = format!("shots/{case}/{role}-{}.jpg", safe(name));
        let target = source.join(&relative);
        let mut picture = open(path)?;
        if picture.width() > SHOT_WIDTH {
            picture = narrowed(&picture, SHOT_WIDTH);
        }
        save(&picture, &target)?;
        stored.insert(name.clone(), target.to_string_lossy().into_owned());
        let label = if shots.len() > 1 { format!("{label} · {name}") } else { label.clone() };
        cells.push(json!({"key": format!("{case}/{role}/{name}"), "image": relative, "label": label, "caption": caption.unwrap_or("")}));
    }
    let mut clip = None;
    if let Some(video) = video {
        let suffix = video.extension().map_or("mp4".into(), |e| e.to_string_lossy());
        let target = f.path.join(format!("{case}{}.{suffix}", if before { "-before" } else { "" }));
        let partial = target.with_extension("partial");
        std::fs::copy(video, &partial).and_then(|_| std::fs::rename(&partial, &target)).map_err(|e| failed(&target, e))?;
        clip = Some(target);
    }
    if cells.is_empty() {
        return Ok(Some(Filed { dir: f.path, shots: stored, clip }));
    }
    let sheet_name = text(evidence, "sheet");
    let path = source.join(sheet_name.map_or_else(|| "sheet.json".into(), |n| format!("sheet-{}.json", safe(n))));
    let mut sheet = match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str::<Value>(&t).map_err(|e| failed(&path, e))?,
        Err(_) => json!({}),
    };
    let sheet_map = sheet.as_object_mut().ok_or(failed(&path, "not a sheet"))?;
    sheet_map.entry("title").or_insert_with(|| json!(format!("{} · {}", f.project, f.ticket)));
    sheet_map.entry("out").or_insert_with(|| json!(format!("../{}.jpg", folder_safe(sheet_name.unwrap_or(&f.ticket)))));
    let removed = sheet_map.get("removed").and_then(Value::as_array).cloned().unwrap_or_default();
    let known = sheet_map.entry("cells").or_insert_with(|| json!([])).as_array_mut().ok_or(failed(&path, "not a sheet"))?;
    cells.retain(|c| !removed.contains(&c["key"]));
    merge(known, cells);
    let drawn = !known.is_empty();
    std::fs::write(&path, format!("{sheet:#}\n")).map_err(|e| failed(&path, e))?;
    if drawn {
        build(&path)?;
    }
    Ok(Some(Filed { dir: f.path, shots: stored, clip }))
}

/// A known cell gets only its new image (its text may have been edited); a new one goes beside its case's, before
/// ahead of after.
fn merge(known: &mut Vec<Value>, new: Vec<Value>) {
    let parts = |c: &Value| {
        let key = c["key"].as_str().unwrap_or_default().to_owned();
        let mut parts = key.split('/').map(str::to_owned);
        (parts.next().unwrap_or_default(), parts.next().unwrap_or_default())
    };
    for cell in new {
        if let Some(old) = known.iter_mut().find(|k| k["key"] == cell["key"]) {
            old["image"] = cell["image"].clone();
            continue;
        }
        let (case, role) = parts(&cell);
        let of_case = |k: &Value| !case.is_empty() && parts(k).0 == case;
        let at = if let Some(i) = known.iter().rposition(|k| parts(k) == (case.clone(), role.clone()) && !case.is_empty()) {
            i + 1
        } else if role == "before" {
            known.iter().position(of_case).unwrap_or(known.len())
        } else {
            known.iter().rposition(of_case).map_or(known.len(), |i| i + 1)
        };
        known.insert(at, cell);
    }
}

/// Leaves of a filed run what is still read: its metrics and the app's log.
pub fn tidy(artifacts: &Path, shots: &[PathBuf]) {
    for shot in shots.iter().filter(|s| s.parent() == Some(artifacts)) {
        let _ = std::fs::remove_file(shot);
    }
}

/// Leaves of a filed run only its metrics and the app's log; its video goes too.
pub fn empty_run(artifacts: &Path, video: Option<&Path>) -> Result<()> {
    for entry in std::fs::read_dir(artifacts).map_err(|e| failed(artifacts, e))?.flatten() {
        let path = entry.path();
        if path.ends_with("metrics.json") || path.ends_with("app.log") {
            continue;
        }
        let is_dir = path.is_dir() && !path.is_symlink();
        if is_dir { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) }.map_err(|e| failed(&path, e))?;
    }
    if let Some(video) = video.filter(|v| v.parent() != Some(artifacts)) {
        let _ = std::fs::remove_file(video);
    }
    Ok(())
}

// MARK: - Sheet

pub(crate) fn open(path: &Path) -> Result<RgbImage> {
    Ok(image::open(path).map_err(|e| failed(path, e))?.to_rgb8())
}

fn narrowed(picture: &RgbImage, width: u32) -> RgbImage {
    let height = (f64::from(picture.height()) * f64::from(width) / f64::from(picture.width())).round().max(1.0) as u32;
    imageops::resize(picture, width, height, imageops::FilterType::Lanczos3)
}

pub(crate) fn save(picture: &RgbImage, path: &Path) -> Result<()> {
    let mut bytes = Vec::new();
    let written = if path.extension().is_some_and(|e| e == "png") {
        picture.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
    } else {
        picture.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, QUALITY))
    };
    written.map_err(|e| failed(path, e))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| failed(dir, e))?;
    }
    let partial = path.with_extension("partial");
    std::fs::write(&partial, bytes).and_then(|()| std::fs::rename(&partial, path)).map_err(|e| failed(path, e))
}

pub(crate) struct Pen(FontVec);

impl Pen {
    pub(crate) fn new() -> Result<Self> {
        let font = FONTS.iter().find_map(|f| FontVec::try_from_vec(std::fs::read(f).ok()?).ok());
        font.map(Pen).ok_or("no font to write the captions with".into())
    }

    fn scale(&self, size: f32) -> PxScale {
        // `size` is the em, as elsewhere; PxScale is the font's height.
        let em = self.0.units_per_em().unwrap_or(1000.0);
        PxScale::from(size * self.0.height_unscaled() / em)
    }

    fn width(&self, text: &str, size: f32) -> f32 {
        let font = self.0.as_scaled(self.scale(size));
        text.chars().map(|c| font.h_advance(font.glyph_id(c))).sum()
    }

    /// Lines no wider than `width`, broken at `\n` and between words.
    fn wrapped(&self, text: &str, size: f32, width: f32) -> Vec<String> {
        let mut lines = Vec::new();
        if text.is_empty() {
            return lines;
        }
        for paragraph in text.split('\n') {
            let mut line = String::new();
            for word in paragraph.split_whitespace() {
                let longer = if line.is_empty() { word.to_owned() } else { format!("{line} {word}") };
                if !line.is_empty() && self.width(&longer, size) > width {
                    lines.push(std::mem::replace(&mut line, word.to_owned()));
                } else {
                    line = longer;
                }
            }
            lines.push(line);
        }
        lines
    }

    pub(crate) fn write(&self, on: &mut RgbImage, (x, y): (u32, u32), text: &str, size: f32, ink: u8) {
        let scale = self.scale(size);
        let font = self.0.as_scaled(scale);
        let (mut at, base) = (x as f32, y as f32 + font.ascent());
        for c in text.chars() {
            let id = font.glyph_id(c);
            let glyph = id.with_scale_and_position(scale, ab_glyph::point(at, base));
            at += font.h_advance(id);
            let Some(outline) = self.0.outline_glyph(glyph) else { continue };
            let from = outline.px_bounds().min;
            outline.draw(|dx, dy, cover| {
                let (px, py) = (from.x as i64 + i64::from(dx), from.y as i64 + i64::from(dy));
                if px >= 0 && py >= 0 && px < i64::from(on.width()) && py < i64::from(on.height()) {
                    let pixel = on.get_pixel_mut(px as u32, py as u32);
                    for channel in &mut pixel.0 {
                        *channel = (f32::from(*channel) * (1.0 - cover) + f32::from(ink) * cover) as u8;
                    }
                }
            });
        }
    }
}

fn beside(base: &Path, path: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    path.strip_prefix("~/").map_or_else(|| base.join(path), |rest| Path::new(&home).join(rest))
}

/// The newest passing run of a task: run folders sort by time.
fn passing(task: &Path) -> Option<(PathBuf, Value)> {
    let mut runs: Vec<PathBuf> = std::fs::read_dir(task).ok()?.flatten().map(|e| e.path()).collect();
    runs.sort();
    runs.into_iter().rev().find_map(|r| {
        let metrics: Value = serde_json::from_slice(&std::fs::read(r.join("metrics.json")).ok()?).ok()?;
        (metrics["status"] == "pass").then_some((r, metrics))
    })
}

fn cell_image(cell: &Value, root: Option<&PathBuf>, base: &Path) -> Result<PathBuf> {
    if let Some(p) = cell["image"].as_str() {
        let p = beside(base, p);
        return if p.is_file() { Ok(p) } else { Err(failed(&p, "not found")) };
    }
    let (Some(task), Some(shot)) = (cell["task"].as_str(), cell["shot"].as_str()) else {
        return Err("give either `image` or both `task` and `shot`".into());
    };
    let own = cell["root"].as_str().map(|r| beside(base, r));
    let dir = own.as_ref().or(root).ok_or("`task` needs `root` (the flows' --artifacts-root)")?.join(task);
    let (run, metrics) = match cell["run"].as_str() {
        Some(r) => (dir.join(r), Value::Null),
        None => passing(&dir).ok_or(format!("no passing run in {}", dir.display()))?,
    };
    let stem = shot.strip_suffix(".png").unwrap_or(shot);
    let path = run.join(format!("{stem}.png"));
    // A filed run's shots are in the evidence folder.
    let filed = metrics["evidence_shots"][stem].as_str().map(PathBuf::from);
    [Some(path.clone()), filed].into_iter().flatten().find(|p| p.is_file()).ok_or(failed(&path, "not found"))
}

/// Draws the sheet a sheet.json describes: its file and size.
fn build(path: &Path) -> Result<(PathBuf, u32, u32, usize)> {
    let spec: Value = serde_json::from_slice(&std::fs::read(path).map_err(|e| failed(path, e))?).map_err(|e| failed(path, e))?;
    let base = path.parent().unwrap_or(Path::new("."));
    let none = Vec::new();
    let cells = spec["cells"].as_array().filter(|c| !c.is_empty()).unwrap_or(&none);
    if cells.is_empty() {
        return Err("the sheet has no cells".into());
    }
    let root = spec["root"].as_str().map(|r| beside(base, r));
    let found: Vec<Result<PathBuf>> = cells.iter().map(|c| cell_image(c, root.as_ref(), base)).collect();
    let wrong: Vec<String> =
        found.iter().enumerate().filter_map(|(i, r)| r.as_ref().err().map(|e| format!("cell {}: {e}", i + 1))).collect();
    if !wrong.is_empty() {
        return Err(wrong.join("; "));
    }
    let width = spec["cell_width"].as_u64().unwrap_or(360).clamp(40, 2000) as u32;
    let columns = (spec["columns"].as_u64().unwrap_or(7).max(1) as usize).min(cells.len());
    let pen = Pen::new()?;
    let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    struct Drawn {
        picture: RgbImage,
        labels: Vec<String>,
        captions: Vec<String>,
    }
    let mut drawn = Vec::new();
    for (cell, image) in cells.iter().zip(found) {
        drawn.push(Drawn {
            picture: narrowed(&open(&image?)?, width),
            labels: pen.wrapped(&word(&cell["label"]), 22.0, width as f32),
            captions: pen.wrapped(&word(&cell["caption"]), 20.0, width as f32),
        });
    }
    let (margin, gap, label_line, caption_line) = (24, 24, 30, 26);
    let title = word(&spec["title"]);
    let top = margin + if title.is_empty() { 0 } else { 58 };
    let rows: Vec<(&[Drawn], u32, u32)> = drawn
        .chunks(columns)
        .map(|row| {
            let words = row.iter().map(|d| d.labels.len() as u32 * label_line + d.captions.len() as u32 * caption_line).max().unwrap_or(0);
            let tall = row.iter().map(|d| d.picture.height()).max().unwrap_or(0);
            (row, if words > 0 { words + 8 } else { 0 }, tall)
        })
        .collect();
    let all_wide = margin * 2 + columns as u32 * (width + gap) - gap;
    let all_tall = top + rows.iter().map(|(_, w, t)| w + t + gap).sum::<u32>() - gap + margin;
    let mut sheet = RgbImage::from_pixel(all_wide, all_tall, Rgb([246, 247, 249]));
    if !title.is_empty() {
        pen.write(&mut sheet, (margin, margin), &title, 34.0, 20);
    }
    let mut y = top;
    for (row, words, tall) in rows {
        for (i, d) in row.iter().enumerate() {
            let x = margin + i as u32 * (width + gap);
            let mut line = y;
            for l in &d.labels {
                pen.write(&mut sheet, (x, line), l, 22.0, 20);
                line += label_line;
            }
            for l in &d.captions {
                pen.write(&mut sheet, (x, line), l, 20.0, 80);
                line += caption_line;
            }
            let frame = RgbImage::from_pixel(width + 2, d.picture.height() + 2, Rgb([200, 200, 200]));
            imageops::replace(&mut sheet, &frame, i64::from(x) - 1, i64::from(y + words) - 1);
            imageops::replace(&mut sheet, &d.picture, i64::from(x), i64::from(y + words));
        }
        y += words + tall + gap;
    }
    let default = format!("{}.jpg", path.file_stem().unwrap_or_default().to_string_lossy());
    let out = beside(base, spec["out"].as_str().unwrap_or(&default));
    save(&sheet, &out)?;
    Ok((out, all_wide, all_tall, cells.len()))
}

/// `anytap evidence <sheet.json>`, or `--folder <project root>`.
pub fn run(args: &[String]) -> Result<i32> {
    match args {
        [flag, root] if flag == "--folder" => {
            let root = std::fs::canonicalize(root).map_err(|e| failed(Path::new(root), e))?;
            let f = folder(&root, &Map::new()).ok_or("not in git: set ANYTAP_EVIDENCE_TICKET (and ANYTAP_EVIDENCE_PROJECT)")?;
            let flows = f.path.join("source/flows");
            std::fs::create_dir_all(&flows).map_err(|e| failed(&flows, e))?;
            println!("FOLDER path={} flows={}", crate::cli::link(&f.path), crate::cli::link(&flows));
        }
        [sheet] if !sheet.starts_with('-') => {
            let path = std::fs::canonicalize(sheet).map_err(|e| failed(Path::new(sheet), e))?;
            let (out, w, h, n) = build(&path)?;
            println!("SHEET cells={n} size={w}x{h} path={}", crate::cli::link(&out));
        }
        _ => return Err("usage: anytap evidence <sheet.json> | --folder <project root>".into()),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_comes_from_the_branch() {
        assert_eq!(tickets_in("feature/ABC-12-fix-crash-2").as_deref(), Some("ABC-12"));
        assert_eq!(tickets_in("ABC-1_ABC-2_ABC-1").as_deref(), Some("ABC-1 ABC-2"));
        assert_eq!(tickets_in("main"), None);
        assert_eq!((safe("a b/ç"), folder_safe("p A/B")), ("a-b".into(), "p A-B".into()));
    }

    #[test]
    fn only_a_pass_or_a_before_run_that_shows_the_bug_counts() {
        let actions = [json!({"type": "tap_label"}), json!({"type": "wait"}), json!({"type": "screenshot"})];
        assert_eq!(outcome(&actions), 2);
        assert!(counts(true, false, "", &actions));
        assert!(!counts(false, false, "02_wait", &actions));
        assert!(counts(false, true, "02_wait", &actions));
        assert!(!counts(false, true, "01_tap_label", &actions) && !counts(false, true, "launch", &actions));
    }

    #[test]
    fn before_goes_ahead_of_after_and_edited_text_stays() {
        let mut known = vec![json!({"key": "a/after/x", "image": "1", "caption": "mine"}), json!({"key": "b/after/x"})];
        merge(&mut known, vec![json!({"key": "a/after/x", "image": "2", "caption": ""}), json!({"key": "a/before/x"}), json!({"key": "a/after/y"})]);
        let keys: Vec<_> = known.iter().map(|c| c["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["a/before/x", "a/after/x", "a/after/y", "b/after/x"]);
        assert_eq!((known[1]["image"].as_str(), known[1]["caption"].as_str()), (Some("2"), Some("mine")));
    }

    #[test]
    fn a_sheet_is_drawn_with_its_words() {
        let dir = std::env::temp_dir().join(format!("anytap-sheet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        save(&RgbImage::from_pixel(100, 200, Rgb([255, 0, 0])), &dir.join("a.png")).unwrap();
        let cells = json!([{"image": "a.png", "label": "Đăng nhập", "caption": "a long caption that has to be broken over lines"}, {"image": "a.png"}]);
        std::fs::write(dir.join("s.json"), json!({"title": "T", "out": "o.png", "cells": cells, "cell_width": 100}).to_string()).unwrap();
        let drawn = build(&dir.join("s.json"));
        std::fs::write(dir.join("bad.json"), json!({"cells": [{"image": "no.png"}]}).to_string()).unwrap();
        let bad = build(&dir.join("bad.json"));
        let picture = open(&dir.join("o.png"));
        std::fs::remove_dir_all(&dir).unwrap();
        let (_, w, h, n) = drawn.unwrap();
        assert_eq!((w, n), (24 * 2 + 100 * 2 + 24, 2));
        assert!(h > 24 + 58 + 200 && bad.is_err());
        assert!(picture.unwrap().pixels().any(|p| p.0[0] < 60 && p.0[1] < 60 && p.0[2] < 60));
    }
}
