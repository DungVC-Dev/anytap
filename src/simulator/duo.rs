//! iPhone Duo: its poses, through Device Hub's buttons, and its two displays.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::device::{lock_dir, png_size, simulator_name};
use super::{Sim, proc, variable};
use crate::phone::Result;

pub(crate) const POSES: [&str; 4] = ["closed", "open", "book", "tabletop"];
pub(crate) const ORIENTATIONS: [&str; 2] = ["portrait", "landscape"];
/// Their framebuffers' widths.
const DISPLAYS: [(&str, &str); 2] = [("outer", "1398"), ("inner", "2007")];
const TOOLBAR: &str = "group 3 of splitter group 1 of group 1 of splitter group 1 of group 1 of window 1";

pub(crate) fn default_orientation(pose: &str) -> &'static str {
    if pose == "closed" || pose == "tabletop" { "portrait" } else { "landscape" }
}

/// The orientation of a pose, checked.
pub(crate) fn orientation(pose: &str, wanted: Option<&str>, context: &str) -> Result<String> {
    if !POSES.contains(&pose) {
        return Err(format!("{context} pose must be one of {}", POSES.join(", ")));
    }
    let value = wanted.filter(|w| !w.is_empty()).unwrap_or(default_orientation(pose));
    if !ORIENTATIONS.contains(&value) {
        return Err(format!("{context} orientation must be one of {}", ORIENTATIONS.join(", ")));
    }
    match pose {
        "book" if value != "landscape" => {
            Err(format!("{context}: book is a vertical fold and requires landscape orientation"))
        }
        "tabletop" if value != "portrait" => {
            Err(format!("{context}: tabletop is a horizontal fold and requires portrait orientation"))
        }
        _ => Ok(value.into()),
    }
}

/// What can be refused of a request before it runs.
pub(crate) fn check_actions(actions: &[Value]) -> Result<()> {
    crate::guard::check_actions(actions)?;
    for (i, a) in actions.iter().enumerate() {
        let kind = a["type"].as_str().unwrap_or_default();
        if kind == "duo" {
            orientation(
                a["pose"].as_str().unwrap_or_default(),
                a["orientation"].as_str(),
                &format!("step {}: duo", i + 1),
            )?;
        }
        let shows = ["screenshot", "motion"].contains(&kind);
        if a.get("display").is_some() && !shows {
            return Err(format!("step {}: display is supported only by screenshot and motion", i + 1));
        }
        if shows && !a["display"].is_null() && a["display"] != "outer" && a["display"] != "inner" {
            return Err(format!("step {}: display must be outer or inner", i + 1));
        }
    }
    Ok(())
}

/// Xcode 27.1 owns the Device Hub that has an iPhone Duo.
pub(crate) fn select_toolchain(simulator: &str, requested: bool) -> Result<()> {
    if variable("DEVELOPER_DIR").is_some() || (!simulator.contains("iPhone Duo") && !requested) {
        return Ok(());
    }
    let xcode = std::env::var("DUO_XCODE").unwrap_or_else(|_| "/Applications/Xcode 27.1.app".into());
    let developer = super::device::expanded(&xcode).join("Contents/Developer");
    if !developer.exists() {
        return Err(format!(
            "iPhone Duo needs Xcode 27.1; set DEVELOPER_DIR or DUO_XCODE (not found: {})",
            developer.display()
        ));
    }
    // Before anything runs beside it.
    unsafe { std::env::set_var("DEVELOPER_DIR", developer) };
    Ok(())
}

pub(crate) fn display_of(pose: &str) -> &'static str {
    if pose == "closed" { "outer" } else { "inner" }
}

fn state_path(udid: &str) -> PathBuf {
    lock_dir().join(format!("{udid}.duo.json"))
}

pub(crate) fn clear_display(udid: &str) {
    let _ = std::fs::remove_file(state_path(udid));
}

fn known_display(display: &str) -> Result<&'static str> {
    let width = DISPLAYS.iter().find(|(name, _)| *name == display).map(|(_, w)| *w);
    width.ok_or_else(|| format!("Duo display must be outer or inner, not {}", proc::quoted(display)))
}

/// The id of a display, in what `simctl io enumerate` lists.
fn display_in(listed: &str, width: &str) -> Option<String> {
    let word = |line: &str, name: &str| {
        Some(line.split_once(name)?.1.trim().split(|c: char| !c.is_ascii_alphanumeric() && c != '-').next()?.to_owned())
    };
    let mut id = String::new();
    for line in listed.lines() {
        if let Some(found) = word(line, "UUID:").filter(|w| w.len() == 36) {
            id = found;
        }
        if word(line, "Default width:").as_deref() == Some(width) && !id.is_empty() {
            return Some(id);
        }
    }
    None
}

impl Sim {
    /// The display the latest pose uses, also one of an earlier command.
    pub(super) fn active_display(&mut self) -> Option<String> {
        if self.duo_display.is_none() {
            let state = std::fs::read(state_path(&self.udid)).ok()?;
            let state: Value = serde_json::from_slice(&state).ok()?;
            self.duo_display = state["display"].as_str().filter(|d| known_display(d).is_ok()).map(str::to_owned);
        }
        self.duo_display.clone()
    }

    fn keep_display(&mut self, display: &str) -> Result<()> {
        let path = state_path(&self.udid);
        let failed = |e: std::io::Error| format!("{}: {e}", path.display());
        std::fs::create_dir_all(lock_dir()).map_err(failed)?;
        let partial = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&partial, format!("{}\n", json!({"display": display})))
            .and_then(|()| std::fs::rename(&partial, &path))
            .map_err(failed)?;
        self.duo_display = Some(display.into());
        Ok(())
    }

    /// `simctl io`'s option for a display.
    pub(super) fn display_option(&mut self, display: Option<&str>) -> Result<Option<String>> {
        let Some(display) = display.map(str::to_owned).or_else(|| self.active_display()) else { return Ok(None) };
        let width = known_display(&display)?;
        let listed = proc::checked(
            &proc::words(&["xcrun", "simctl", "io", &self.udid, "enumerate"]),
            proc::Options { timeout: Some(10.0), ..Default::default() },
        )?;
        let id = display_in(&listed.out, width)
            .ok_or_else(|| format!("iPhone Duo {display} display is not available; open the device in Device Hub"))?;
        Ok(Some(format!("--display={id}")))
    }

    fn click(&mut self, button: u8) -> Result<()> {
        self.ensure_device_hub()?;
        let press = format!(
            "tell application \"System Events\" to tell process \"DeviceHub\" to click button {button} of {TOOLBAR}"
        );
        let script = |s: &str| proc::run_for(&["osascript", "-e", s], 15.0);
        let mut result = script(&press)?;
        if result.code != 0 {
            let reopen = |name: &str| {
                format!(
                    "tell application \"System Events\" to tell process \"DeviceHub\" to click \
                     (first menu item of menu 1 of menu bar item \"Window\" of menu bar 1 whose name contains \"{name}\")"
                )
            };
            // Some Device Hubs name the menu item after the device, not its UDID.
            if script(&reopen(&self.udid))?.code != 0 {
                let name = simulator_name(&self.udid);
                script(&reopen(if name.is_empty() { "iPhone Duo" } else { &name }))?;
            }
            proc::sleep(2.0)?;
            result = script(&press)?;
        }
        if result.code != 0 {
            return Err(
                "Device Hub's iPhone Duo controls are not reachable; open its device window and allow Accessibility"
                    .into(),
            );
        }
        proc::sleep(3.0)
    }

    fn is_landscape(&mut self, display: &str) -> Result<bool> {
        let probe = std::env::temp_dir().join(format!("fast-ui-duo-{}-{}.png", self.udid, std::process::id()));
        let size = self.screenshot(&probe, Some(display)).and_then(|()| png_size(&probe));
        let _ = std::fs::remove_file(&probe);
        size.map(|(w, h)| w > h)
    }

    fn turn(&mut self, display: &str, orientation: &str, pose: &str) -> Result<()> {
        for clicks in 0..4 {
            if self.is_landscape(display)? == (orientation == "landscape") {
                return Ok(());
            }
            if clicks < 3 {
                self.click(4)?;
            }
        }
        Err(format!("iPhone Duo {pose} did not reach {orientation} orientation after 3 Device Hub rotate clicks"))
    }

    /// Takes a pose; the display the app is then on.
    pub(crate) fn set_pose(&mut self, pose: &str, wanted: Option<&str>) -> Result<&'static str> {
        let wanted = orientation(pose, wanted, "Duo")?;
        let name = simulator_name(&self.udid);
        if !name.is_empty() && !name.contains("iPhone Duo") {
            return Err(format!("duo needs an iPhone Duo simulator, not {}", proc::quoted(&name)));
        }
        let display = display_of(pose);
        // Flat first gives the inner display an orientation that can be read; the fold then makes a book of a
        // landscape, a tabletop of a portrait.
        self.click(if pose == "closed" { 5 } else { 7 })?;
        self.turn(display, &wanted, pose)?;
        if pose == "book" || pose == "tabletop" {
            self.click(6)?;
        }
        self.keep_display(display)?;
        self.invalidate();
        Ok(display)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poses_have_their_orientations() {
        assert_eq!(orientation("closed", None, "x").as_deref(), Ok("portrait"));
        assert_eq!(orientation("open", Some("portrait"), "x").as_deref(), Ok("portrait"));
        assert!(orientation("book", Some("portrait"), "x").unwrap_err().contains("book is a vertical fold"));
        assert!(orientation("tabletop", Some("landscape"), "x").is_err() && orientation("flat", None, "x").is_err());
        assert!(check_actions(&[json!({"type": "duo", "pose": "flat"})]).unwrap_err().starts_with("step 1: duo pose"));
        assert!(check_actions(&[json!({"type": "wait", "display": "outer"})]).is_err());
        assert!(check_actions(&[json!({"type": "screenshot", "display": "left"})]).is_err());
        assert!(check_actions(&[json!({"type": "screenshot", "display": "inner"})]).is_ok());
    }

    #[test]
    fn a_display_is_found_by_its_width() {
        let listed = "Port:\n UUID: 00000000-0000-0000-0000-00000000000A\n Default width: 1398\nPort:\n UUID: 00000000-0000-0000-0000-00000000000B\n Default width: 2007\n";
        assert_eq!(display_in(listed, "2007").as_deref(), Some("00000000-0000-0000-0000-00000000000B"));
        assert_eq!(display_in(listed, "99"), None);
    }

    #[test]
    fn a_display_outlives_the_command() {
        let mut sim = Sim::new("DUO-KEPT");
        sim.keep_display("inner").unwrap();
        assert_eq!(Sim::new("DUO-KEPT").active_display().as_deref(), Some("inner"));
        clear_display("DUO-KEPT");
        assert_eq!(Sim::new("DUO-KEPT").active_display(), None);
    }
}
