//! Installs or updates the programs anytap drives a Simulator with, as engines/vendor/tools.json pins them.

use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::cli::{expanded, home};
use crate::media::{run_for, sha256};
use crate::options::{self, Scratch, matching, resolved};
use crate::phone::Result;
use crate::report::ascii_json;

struct Spec {
    name: &'static str,
    api: &'static str,
    /// The asset's name, with the version between.
    asset: (&'static str, &'static str),
    host: &'static str,
    archive_binary: &'static str,
    env: &'static str,
}

const SPECS: [Spec; 2] = [
    Spec {
        name: "axe",
        api: "https://api.github.com/repos/cameroncooke/AXe/releases/latest",
        asset: ("AXe-macOS-v", "-universal.tar.gz"),
        host: "https://github.com/cameroncooke/AXe/releases/download/",
        archive_binary: "axe",
        env: "ANYTAP_AXE_DIR",
    },
    Spec {
        name: "baguette",
        api: "https://api.github.com/repos/tddworks/baguette/releases/latest",
        asset: ("baguette_v", "_macOS_arm64.tar.gz"),
        host: "https://github.com/tddworks/baguette/releases/download/",
        archive_binary: "Baguette",
        env: "ANYTAP_BAGUETTE_DIR",
    },
];

fn spec(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.name == name)
}

impl Spec {
    /// The version in an asset's name.
    fn version<'a>(&self, asset: &'a str) -> Option<&'a str> {
        asset.strip_prefix(self.asset.0)?.strip_suffix(self.asset.1).filter(|v| !v.is_empty() && !v.contains('/'))
    }

    fn home(&self) -> PathBuf {
        let default = || home().join(".local/share/anytap").join(self.name);
        std::env::var(self.env).map_or_else(|_| default(), |v| expanded(&v))
    }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn failed(path: &Path) -> impl FnOnce(std::io::Error) -> String {
    move |e| format!("{}: {e}", path.display())
}

fn base(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or(url)
}

// MARK: - Pins

fn pin_path(root: &Path) -> PathBuf {
    root.join("vendor/tools.json")
}

fn read_pins(root: &Path) -> Result<Value> {
    let path = pin_path(root);
    let wrong = |e: String| format!("cannot read tool pins {}: {e}", path.display());
    let bytes = std::fs::read(&path).map_err(|e| wrong(e.to_string()))?;
    let pins: Value = serde_json::from_slice(&bytes).map_err(|e| wrong(e.to_string()))?;
    check_pins(&pins, &path)?;
    Ok(pins)
}

fn check_pins(pins: &Value, path: &Path) -> Result<()> {
    if pins.as_object().is_none_or(|p| p.len() != SPECS.len() || SPECS.iter().any(|s| !p.contains_key(s.name))) {
        return Err(format!("{} must pin exactly: {}", path.display(), SPECS.map(|s| s.name).join(", ")));
    }
    let matches = |pattern: &str, t: &str| Regex::new(pattern).is_ok_and(|r| r.is_match(t));
    for s in &SPECS {
        let (name, pin) = (s.name, &pins[s.name]);
        if ["version", "url", "sha256", "license"].iter().any(|k| pin.get(k).is_none()) {
            return Err(format!("invalid {name} pin"));
        }
        let (version, url) = (text(pin, "version"), text(pin, "url"));
        if !matches(r"^[0-9]+(?:\.[0-9]+)+$", version) {
            return Err(format!("invalid {name} pinned version: '{version}'"));
        }
        if !url.starts_with(s.host) || s.version(base(url)) != Some(version) {
            return Err(format!("{name} pinned version and archive URL do not match"));
        }
        if !matches("^[0-9a-f]{64}$", text(pin, "sha256")) {
            return Err(format!("invalid {name} pinned sha256"));
        }
        if name == "baguette" && pin["architectures"] != serde_json::json!(["arm64"]) {
            return Err("baguette release asset must declare its arm64 architecture".into());
        }
    }
    Ok(())
}

fn write_pins(root: &Path, pins: &Value) -> Result<()> {
    let path = pin_path(root);
    let partial = path.with_file_name(format!(".tools.json.{}.tmp", std::process::id()));
    std::fs::write(&partial, ascii_json(pins) + "\n").and_then(|()| std::fs::rename(&partial, &path)).map_err(failed(&path))
}

// MARK: - Archives

fn curl(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("curl").args(["-fsSL", "-A", "anytap"]).args(args).output().map_err(|e| format!("curl: {e}"))?;
    if out.status.success() { Ok(out.stdout) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
}

fn download(url: &str, to: &Path) -> Result<()> {
    // 120 seconds without a byte.
    curl(&["--connect-timeout", "120", "--speed-limit", "1", "--speed-time", "120", "-o", &to.to_string_lossy(), url]).map(drop)
}

/// The version and address of the latest release.
fn latest_release(s: &Spec, release: &Value) -> Result<(String, String)> {
    let tag = text(release, "tag_name");
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    let found = release["assets"].as_array().into_iter().flatten().find(|a| {
        !tag.is_empty() && s.version(text(a, "name")) == Some(tag) && text(a, "browser_download_url").starts_with(s.host)
    });
    let what = if s.name == "axe" { "universal macOS" } else { "macOS arm64" };
    let shown = if tag.is_empty() { "?" } else { tag };
    let url = found.map(|a| text(a, "browser_download_url")).ok_or(format!("{} release v{shown} has no prebuilt {what} tarball", s.name))?;
    Ok((tag.into(), url.into()))
}

fn checksum(path: &Path) -> Result<String> {
    Ok(sha256(&std::fs::read(path).map_err(failed(path))?))
}

/// The pinned archive: the one shipped, else downloaded to `scratch`.
fn checked_archive(s: &Spec, root: &Path, pin: &Value, scratch: &Path) -> Result<PathBuf> {
    let name = base(text(pin, "url"));
    let shipped = root.join("vendor").join(name);
    let archive = if pin["vendored"] == true && shipped.exists() { shipped } else { scratch.join(name) };
    if archive.starts_with(scratch) {
        download(text(pin, "url"), &archive)?;
    }
    let (wanted, actual) = (text(pin, "sha256"), checksum(&archive)?);
    if actual != wanted {
        return Err(format!("{} archive checksum mismatch: expected {wanted}, got {actual}", s.name));
    }
    Ok(archive)
}

/// Whether `path`, from a folder, stays in it.
fn inside(path: &Path) -> bool {
    let mut depth = 0;
    for part in path.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth -= 1,
            Component::CurDir => {}
            _ => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

fn tar(args: &[&str], archive: &Path, after: &[&Path]) -> Result<String> {
    let mut command = Command::new("/usr/bin/tar");
    let out = command.args(args).arg(archive).args(after).output().map_err(|e| format!("tar: {e}"))?;
    if !out.status.success() {
        return Err(format!("{}: {}", archive.display(), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Unpacks what writes nowhere else: neither a path nor a link leads out of `to`.
fn safe_extract(archive: &Path, to: &Path) -> Result<()> {
    let names = tar(&["-tzf"], archive, &[])?;
    if let Some(name) = names.lines().find(|n| !inside(Path::new(n))) {
        return Err(format!("archive contains an unsafe path: {name}"));
    }
    tar(&["-xzf"], archive, &[Path::new("-C"), to])?;
    check_links(to, to)
}

fn check_links(dir: &Path, root: &Path) -> Result<()> {
    for path in matching(dir, "", "") {
        if path.is_symlink() {
            let target = std::fs::read_link(&path).map_err(failed(&path))?;
            let from = path.parent().and_then(|p| p.strip_prefix(root).ok()).unwrap_or(Path::new(""));
            if target.is_absolute() || !inside(&from.join(&target)) {
                return Err(format!("archive contains an unsafe path: {}", path.strip_prefix(root).unwrap_or(&path).display()));
            }
        } else if path.is_dir() {
            check_links(&path, root)?;
        }
    }
    Ok(())
}

fn named(dir: &Path, name: &str, found: &mut Vec<PathBuf>) {
    for path in matching(dir, "", "") {
        if path.is_dir() && !path.is_symlink() {
            named(&path, name, found);
        } else if path.is_file() && path.file_name().is_some_and(|n| n == name) {
            found.push(path);
        }
    }
}

/// Unpacks an archive: its program.
fn extracted(s: &Spec, archive: &Path, to: &Path) -> Result<PathBuf> {
    safe_extract(archive, to)?;
    let mut found = Vec::new();
    named(to, s.archive_binary, &mut found);
    match found.len() {
        1 => Ok(found.remove(0)),
        n => Err(format!("{} archive has {n} '{}' binaries, expected one", s.name, s.archive_binary)),
    }
}

fn binary_version(binary: &Path) -> Option<String> {
    let out = run_for(Command::new(binary).arg("--version"), Duration::from_secs(15)).ok().filter(|o| o.status.success())?;
    let said = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Regex::new(r"\d+(?:\.\d+)+").ok()?.find(&said).map(|m| m.as_str().to_owned())
}

// MARK: - Install

fn selected(name: &str) -> Result<Vec<String>> {
    if name != "all" {
        return Ok(vec![name.into()]);
    }
    let wanted = std::env::var("ANYTAP_INSTALL_TOOLS").unwrap_or("axe,baguette".into());
    let names: Vec<String> = wanted.split(',').map(|n| n.trim().to_owned()).filter(|n| !n.is_empty()).collect();
    let mut unknown: Vec<&str> = names.iter().map(String::as_str).filter(|n| spec(n).is_none()).collect();
    unknown.sort_unstable();
    unknown.dedup();
    if unknown.is_empty() { Ok(names) } else { Err(format!("unknown ANYTAP_INSTALL_TOOLS: {}", unknown.join(", "))) }
}

fn healthy(s: &Spec, home: &Path, pin: &Value) -> bool {
    let installed = std::fs::read(home.join(".anytap-pin.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    installed.is_some_and(|i| i["version"] == pin["version"] && i["sha256"] == pin["sha256"])
        && binary_version(&home.join(s.name)).as_deref() == pin["version"].as_str()
}

fn write_wrapper(s: &Spec, home: &Path) -> Result<()> {
    let bin = std::env::var("ANYTAP_BIN_DIR").map_or_else(|_| crate::cli::home().join(".local/bin"), |v| expanded(&v));
    std::fs::create_dir_all(&bin).map_err(failed(&bin))?;
    let wrapper = home.join(format!("run-{}", s.name));
    let partial = home.join(format!(".run-{}.{}.tmp", s.name, std::process::id()));
    std::fs::write(&partial, format!("#!/bin/bash\nexec \"{}\" \"$@\"\n", home.join(s.name).display()))
        .and_then(|()| std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| std::fs::rename(&partial, &wrapper))
        .map_err(failed(&wrapper))
}

/// The folder of a tool, ready to go to its place.
fn staged(s: &Spec, root: &Path, pin: &Value, archive: &Path, unpacked: &Path, staged: &Path) -> Result<()> {
    let program = extracted(s, archive, unpacked)?;
    crate::cli::copy(program.parent().unwrap_or(unpacked), staged).map_err(failed(staged))?;
    let target = staged.join(s.name);
    if s.archive_binary != s.name {
        std::fs::rename(staged.join(s.archive_binary), &target).map_err(failed(&target))?;
    }
    let (actual, wanted) = (binary_version(&target), text(pin, "version"));
    if actual.as_deref() != Some(wanted) {
        return Err(format!("{} archive runs as {}, expected {wanted}", s.name, actual.as_deref().unwrap_or("unknown")));
    }
    let license = root.join("vendor").join(text(pin, "license_file"));
    if !license.is_file() {
        return Err(format!("{} licence file is missing: {}", s.name, license.display()));
    }
    std::fs::copy(&license, staged.join("LICENSE"))
        .and_then(|_| std::fs::write(staged.join("NOTICE"), format!("{}\n", text(pin, "notice").trim_end())))
        .and_then(|()| std::fs::write(staged.join(".anytap-pin.json"), ascii_json(pin) + "\n"))
        .map_err(failed(staged))?;
    let _ = Command::new("xattr").args(["-dr", "com.apple.quarantine"]).arg(staged).output();
    Ok(())
}

fn install_one(s: &Spec, root: &Path, force: bool) -> Result<()> {
    let pin = &read_pins(root)?[s.name];
    let (name, version, home) = (s.name, text(pin, "version"), s.home());
    if !force && healthy(s, &home, pin) {
        write_wrapper(s, &home)?;
        println!("{name}: pinned {version} already installed at {}", home.display());
        return Ok(());
    }
    if name == "baguette" && std::env::consts::ARCH != "aarch64" {
        return Err("baguette publishes a prebuilt macOS arm64 asset only; this Mac is not arm64".into());
    }
    let scratch = Scratch::new(&std::env::temp_dir(), &format!("anytap-{name}"))?;
    let archive = checked_archive(s, root, pin, &scratch.0)?;
    let parent = home.parent().unwrap_or(Path::new("/"));
    let unpacked = Scratch::new(parent, &format!(".{name}-unpack"))?;
    let ready = Scratch::new(parent, &format!(".{name}-install"))?;
    staged(s, root, pin, &archive, &unpacked.0, &ready.0)?;
    if let Ok(m) = home.symlink_metadata() {
        if m.is_dir() { std::fs::remove_dir_all(&home) } else { std::fs::remove_file(&home) }.map_err(failed(&home))?;
    }
    std::fs::rename(&ready.0, &home).map_err(failed(&home))?;
    write_wrapper(s, &home)?;
    println!("{name}: installed pinned {version} into {}", home.display());
    Ok(())
}

fn install(name: &str, root: &Path, force: bool) -> Result<()> {
    for tool in selected(name)? {
        let s = spec(&tool).ok_or("no such tool")?;
        match install_one(s, root, force) {
            Err(e) if name == "all" && tool == "baguette" => eprintln!(
                "note: optional baguette was not installed ({e}); anytap simulator and anytap runner are ready. \
                 Retry with: anytap tools install baguette"
            ),
            done => done?,
        }
    }
    Ok(())
}

fn update_one(s: &Spec, root: &Path, install_local: bool) -> Result<()> {
    let name = s.name;
    let mut pins = read_pins(root)?;
    let answer = curl(&["--max-time", "10", "-H", "Accept: application/vnd.github+json", s.api])?;
    let release: Value = serde_json::from_slice(&answer).map_err(|e| format!("{}: {e}", s.api))?;
    let (version, url) = latest_release(s, &release)?;
    let scratch = Scratch::new(&std::env::temp_dir(), &format!("anytap-{name}-update"))?;
    let archive = scratch.0.join(base(&url));
    download(&url, &archive)?;
    let unpacked = Scratch::new(&std::env::temp_dir(), &format!("anytap-{name}-verify"))?;
    let actual = binary_version(&extracted(s, &archive, &unpacked.0)?);
    if actual.as_ref() != Some(&version) {
        return Err(format!("{name} release runs as {}, expected {version}", actual.as_deref().unwrap_or("unknown")));
    }
    let sum = checksum(&archive)?;
    for (key, value) in [("version", &version), ("url", &url), ("sha256", &sum)] {
        pins[name][key] = Value::String(value.clone());
    }
    if pins[name]["vendored"] == true {
        let vendor = root.join("vendor");
        let target = vendor.join(base(&url));
        let partial = vendor.join(format!(".{}.{}.tmp", base(&url), std::process::id()));
        std::fs::copy(&archive, &partial).and_then(|_| std::fs::rename(&partial, &target)).map_err(failed(&target))?;
        for old in matching(&vendor, s.asset.0, s.asset.1).iter().filter(|o| **o != target) {
            std::fs::remove_file(old).map_err(failed(old))?;
        }
    }
    write_pins(root, &pins)?;
    println!("{name}: pinned {version} ({sum})");
    if install_local { install_one(s, root, true) } else { Ok(()) }
}

const HELP: &str = "usage: anytap tools [-h] [--root ROOT] [--no-install] [--force]
                    {install,update} [{axe,baguette,all}]

Install or update the project-managed tools pinned in vendor/tools.json.

positional arguments:
  {install,update}
  {axe,baguette,all}

options:
  -h, --help          show this help message and exit
  --root ROOT
  --no-install        Update repo pins without installing locally
  --force             Reinstall even when the current pin is healthy";

pub fn main(args: &[String]) -> Result<i32> {
    let o = match options::parse(HELP, args, &["--root"], &["--no-install", "--force"], 2) {
        Ok(o) => o,
        Err(code) => return Ok(code),
    };
    let Some(command) = o.words.first() else { return Ok(o.wrong("the following arguments are required: command")) };
    if !["install", "update"].contains(&command.as_str()) {
        return Ok(o.wrong(&format!("argument command: invalid choice: '{command}' (choose from 'install', 'update')")));
    }
    let tool = o.words.get(1).map_or("all", String::as_str);
    if tool != "all" && spec(tool).is_none() {
        return Ok(o.wrong(&format!("argument tool: invalid choice: '{tool}' (choose from 'axe', 'baguette', 'all')")));
    }
    let root = match o.get("--root") {
        Some(root) => resolved(Path::new(root)),
        None => crate::cli::package()?.join("engines"),
    };
    let done = if command == "install" {
        install(tool, &root, o.has("--force"))
    } else {
        let all = selected(tool).map(|names| names.into_iter().filter_map(|n| spec(&n)).collect::<Vec<_>>());
        all.and_then(|all| all.into_iter().try_for_each(|s| update_one(s, &root, !o.has("--no-install"))))
    };
    if let Err(e) = &done {
        eprintln!("error: {e}");
    }
    Ok(i32::from(done.is_err()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_pins_shipped_are_valid_and_others_are_not() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("engines");
        let pins = read_pins(&root).unwrap();
        let wrong = |change: fn(&mut Value)| {
            let mut pins = pins.clone();
            change(&mut pins);
            check_pins(&pins, Path::new("p")).unwrap_err()
        };
        assert_eq!(wrong(|p| p["axe"]["version"] = json!("9.9.9")), "axe pinned version and archive URL do not match");
        assert_eq!(wrong(|p| p["axe"]["version"] = json!("latest")), "invalid axe pinned version: 'latest'");
        assert_eq!(wrong(|p| p["axe"]["url"] = json!("https://example.com/AXe-macOS-v1.8.0-universal.tar.gz")), "axe pinned version and archive URL do not match");
        assert_eq!(wrong(|p| p["baguette"]["sha256"] = json!("12")), "invalid baguette pinned sha256");
        assert_eq!(wrong(|p| p["baguette"]["architectures"] = json!(["x86_64"])), "baguette release asset must declare its arm64 architecture");
        assert_eq!(wrong(|p| p["axe"] = json!({})), "invalid axe pin");
        assert_eq!(wrong(|p| p["more"] = json!({})), "p must pin exactly: axe, baguette");
    }

    #[test]
    fn a_release_needs_the_right_archive() {
        let s = spec("axe").unwrap();
        let name = "AXe-macOS-v1.9.0-universal.tar.gz";
        let release = |name: &str, host: &str| json!({"tag_name": "v1.9.0", "assets": [{"name": "x"}, {"name": name, "browser_download_url": format!("{host}v1.9.0/{name}")}]});
        assert_eq!(latest_release(s, &release(name, s.host)).unwrap(), ("1.9.0".into(), format!("{}v1.9.0/{name}", s.host)));
        assert!(latest_release(s, &release(name, "https://example.com/")).is_err());
        assert!(latest_release(s, &release("AXe-macOS-v1.8.0-universal.tar.gz", s.host)).is_err());
        assert_eq!(latest_release(s, &json!({})).unwrap_err(), "axe release v? has no prebuilt universal macOS tarball");
    }

    #[test]
    fn an_archive_writes_only_in_its_folder() {
        assert!(inside(Path::new("./a/../b")) && inside(Path::new("a/b")) && inside(Path::new("./")));
        assert!(!inside(Path::new("../a")) && !inside(Path::new("a/../../b")) && !inside(Path::new("/a")));
        let dir = Scratch::new(&std::env::temp_dir(), "anytap-tools").unwrap();
        for (name, target) in [("in", "a"), ("out", "/etc/hosts"), ("up", "../../x")] {
            let (from, to) = (dir.0.join(name), dir.0.join(format!("{name}-to")));
            std::fs::create_dir_all(from.join("deep")).unwrap();
            std::fs::create_dir_all(&to).unwrap();
            std::fs::write(from.join("deep/a"), "x").unwrap();
            std::os::unix::fs::symlink(target, from.join("deep/link")).unwrap();
            let archive = dir.0.join(format!("{name}.tar.gz"));
            assert!(Command::new("/usr/bin/tar").arg("-czf").arg(&archive).arg("-C").arg(&from).arg(".").status().unwrap().success());
            assert_eq!(safe_extract(&archive, &to).is_ok(), name == "in", "{name}");
        }
        let archive = dir.0.join("evil.tar.gz");
        let made = Command::new("/usr/bin/tar").arg("-czPf").arg(&archive).arg("-C").arg(dir.0.join("in/deep")).arg("../../in/deep/a").status();
        assert!(made.unwrap().success());
        assert!(safe_extract(&archive, &dir.0.join("in-to")).unwrap_err().starts_with("archive contains an unsafe path: ../../"));
    }

    #[test]
    fn a_program_says_its_version() {
        assert_eq!(binary_version(Path::new("/usr/bin/false")), None);
        assert!(binary_version(Path::new("/usr/bin/curl")).is_some());
    }
}
