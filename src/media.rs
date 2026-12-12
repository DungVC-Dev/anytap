//! Stand-in: the video helpers are ported elsewhere, with these signatures.

use std::path::{Path, PathBuf};

pub fn shrink_video(source: &Path, target: Option<&Path>) -> Option<PathBuf> {
    let target = target.unwrap_or(source);
    (source == target || std::fs::rename(source, target).is_ok()).then(|| target.to_owned())
}

pub fn publish_video(task_dir: &Path, video: &Path, passed: bool, session: &str) -> Option<PathBuf> {
    if !video.exists() {
        return None;
    }
    if !passed {
        return Some(video.to_owned());
    }
    let name = if session.is_empty() { "final.mp4".into() } else { format!("final-{session}.mp4") };
    let kept = task_dir.join(name);
    std::fs::rename(video, &kept).ok()?;
    Some(kept)
}

pub fn prune_artifacts(_root: &Path, _keep_days: f64) -> usize {
    0
}
