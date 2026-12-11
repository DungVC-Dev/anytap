//! The arguments of the commands that were scripts of their own, and the paths in them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct Options {
    command: String,
    usage: String,
    pub words: Vec<String>,
    values: HashMap<String, String>,
}

/// Reads `args`: `--name value`, `--name=value`, `flags` and up to `words` other words. `help` starts with the
/// usage, up to an empty line. The error is the exit code, with everything said.
pub fn parse(help: &str, args: &[String], valued: &[&str], flags: &[&str], words: usize) -> Result<Options, i32> {
    let usage = help.split("\n\n").next().unwrap_or_default().to_owned();
    let command = usage.split(" [").next().unwrap_or_default().trim_start_matches("usage: ").to_owned();
    let mut o = Options { command, usage, words: Vec::new(), values: HashMap::new() };
    let mut unknown = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        let (name, inline) = a.split_once('=').map_or((a.as_str(), None), |(n, v)| (n, Some(v.to_owned())));
        if ["-h", "--help"].contains(&a.as_str()) {
            println!("{help}");
            return Err(0);
        } else if valued.contains(&name) {
            let value = inline.or_else(|| args.next().filter(|v| !is_option(v)).cloned());
            let Some(value) = value else { return Err(o.wrong(&format!("argument {name}: expected one argument"))) };
            o.values.insert(name.to_owned(), value);
        } else if flags.contains(&a.as_str()) {
            o.values.insert(a.clone(), String::new());
        } else if is_option(a) || o.words.len() == words {
            unknown.push(a.as_str());
        } else {
            o.words.push(a.clone());
        }
    }
    if unknown.is_empty() { Ok(o) } else { Err(o.wrong(&format!("unrecognized arguments: {}", unknown.join(" ")))) }
}

fn is_option(a: &str) -> bool {
    a.len() > 1 && a.starts_with('-') && !a.contains(' ') && a.parse::<f64>().is_err()
}

impl Options {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    pub fn number<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, i32> {
        let Some(v) = self.get(name) else { return Ok(default) };
        v.parse().map_err(|_| self.wrong(&format!("argument {name}: not a number: '{v}'")))
    }

    /// Says what is wrong: the exit code.
    pub fn wrong(&self, why: &str) -> i32 {
        eprintln!("{}\n{}: error: {why}", self.usage, self.command);
        2
    }
}

/// `path` from the root, its links followed as far as it exists.
pub fn resolved(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let path = if text == "~" { crate::cli::home() } else { crate::cli::expanded(&text) };
    let path = std::path::absolute(&path).unwrap_or(path);
    std::fs::canonicalize(&path).unwrap_or_else(|_| match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => resolved(dir).join(name),
        _ => path,
    })
}

pub fn link(path: &Path) -> String {
    crate::cli::link(&resolved(path))
}

/// The files and folders in `dir` whose names start and end so, in order.
pub fn matching(dir: &Path, start: &str, end: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    found.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() >= start.len() + end.len() && n.starts_with(start) && n.ends_with(end)));
    found.sort();
    found
}

/// The `metrics.json` of every run under an artifacts root, `<root>/<task>/<run>/`.
pub fn metrics(root: &Path) -> Vec<PathBuf> {
    let runs = matching(root, "", "").into_iter().flat_map(|task| matching(&task, "", ""));
    runs.map(|run| run.join("metrics.json")).filter(|m| m.is_file()).collect()
}

/// A folder of its own, gone with the value.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(dir: &Path, name: &str) -> crate::phone::Result<Self> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<Options, i32> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse("usage: anytap x [-h]\n\nmore", &args, &["--a", "--n"], &["--yes"], 1)
    }

    #[test]
    fn options_are_read_as_argparse_did() {
        let o = read(&["--a=1=2", "word", "--yes", "--n", "-1.5"]).ok().unwrap();
        assert_eq!((o.get("--a"), o.words.as_slice(), o.has("--yes")), (Some("1=2"), &["word".to_owned()][..], true));
        assert_eq!(o.number("--n", 0.0), Ok(-1.5));
        assert_eq!(o.number("--a", 0.0), Err(2));
        assert_eq!(o.command, "anytap x");
        for (args, code) in [(&["--a"][..], 2), (&["--a", "--yes"], 2), (&["--z"], 2), (&["a", "b"], 2), (&["-h"], 0)] {
            assert_eq!(read(args).err(), Some(code), "{args:?}");
        }
    }

    #[test]
    fn a_path_that_is_not_there_is_resolved_as_far_as_it_is() {
        assert_eq!(resolved(Path::new("/tmp/anytap-no/such.json")), Path::new("/private/tmp/anytap-no/such.json"));
    }
}
