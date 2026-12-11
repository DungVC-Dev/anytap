//! Stand-in: the "tools" port of fast_media.py replaces this file.

use std::path::{Path, PathBuf};

pub const VIDEO_SUFFIXES: [&str; 3] = [".mp4", ".mov", ".m4v"];

pub fn shrink_video(source: &Path, target: Option<&Path>) -> Option<PathBuf> {
    let target = target.unwrap_or(source);
    std::fs::rename(source, target).ok()?;
    Some(target.to_owned())
}

pub fn publish_video(_task_dir: &Path, video: &Path, _passed: bool, _session: &str) -> Option<PathBuf> {
    video.exists().then(|| video.to_owned())
}

pub fn prune_artifacts(_root: &Path, _keep_days: f64) -> usize {
    0
}
