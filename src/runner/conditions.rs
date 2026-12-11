//! `network_condition` and `low_power` steps: each becomes ordinary Settings steps. What is switched on is
//! remembered per iPhone and switched off when the flow ends, at `stop`, or by `conditions off`: Network Link
//! Conditioner outlives the app and makes every later run on a shared phone look broken.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{number, shown, truthy};
use crate::phone::Result;

const SETTINGS: &str = "com.apple.Preferences";
const NETWORK_PROFILES: [&str; 9] =
    ["100% Loss", "3G", "DSL", "Edge", "High Latency DNS", "LTE", "Very Bad Network", "Wi-Fi", "Wi-Fi 802.11ac"];
const REFUSED: &str = "100% Loss also cuts the USB link the runner answers on, so nothing could switch it off again; \
test a dead network with Airplane Mode or Very Bad Network instead";

/// Opens Settings › [parent ›] row. Settings may reopen on the page it was left on, so each step there is
/// optional, and the last waits for what only that page shows.
fn open_page(row: &str, marker: &Value, parent: Option<&str>) -> Vec<Value> {
    // The start page draws its account banners after launch and moves every row down: a tap waits for that.
    let mut steps = vec![json!({"type": "launch"}), json!({"type": "pause", "seconds": 1.5})];
    for label in parent.into_iter().chain([row]) {
        // In the upper half: near the bottom the row sits under the floating search bar (iOS 26).
        steps.push(json!({"type": "scroll_to", "label": label, "frame": {"max_y": 450}, "optional": true, "max_swipes": 8}));
        steps.push(json!({"type": "tap_label", "label": label, "optional": true}));
    }
    steps.push(with(marker, json!({"type": "wait", "timeout": 6})));
    steps
}

fn with(marker: &Value, mut step: Value) -> Value {
    for (key, value) in marker.as_object().into_iter().flatten() {
        step[key] = value.clone();
    }
    step
}

fn in_settings(mut steps: Vec<Value>) -> Vec<Value> {
    for step in &mut steps {
        step["app"] = json!(SETTINGS);
    }
    steps
}

pub fn network_value(action: &Value) -> Result<&'static str> {
    let value = action.get("profile").or(action.get("value")).map(shown).unwrap_or_default();
    let value = value.trim();
    if ["off", "none", ""].contains(&value.to_lowercase().as_str()) {
        return Ok("off");
    }
    match NETWORK_PROFILES.iter().find(|p| p.to_lowercase() == value.to_lowercase()) {
        Some(p) if *p == "100% Loss" => Err(format!("network_condition {p}: {REFUSED}")),
        Some(p) => Ok(p),
        None => Err(format!(
            "network_condition profile '{value}' is not a Network Link Conditioner preset; use one of {} or off",
            NETWORK_PROFILES.join(", ")
        )),
    }
}

pub fn low_power_value(action: &Value) -> Result<bool> {
    let value = action.get("on").or(action.get("value")).map(shown).unwrap_or_default();
    match value.to_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err("low_power needs \"on\": true or false".into()),
    }
}

fn network_steps(profile: &str) -> Vec<Value> {
    let switch = json!({"label": "Enable", "element_type": "Switch"});
    let mut steps = open_page("Network Link Conditioner", &switch, Some("Developer"));
    if profile != "off" {
        steps.push(json!({"type": "tap_label", "label": profile, "element_type": "Cell"}));
    }
    steps.push(with(&switch, json!({"type": "set_switch", "on": profile != "off"})));
    in_settings(steps)
}

fn low_power_steps(on: bool) -> Vec<Value> {
    let switch = json!({"label": "Low Power Mode", "element_type": "Switch"});
    // Battery draws its cards after the push and moves the switch down, off the screen: wait, then scroll to it.
    let title = json!({"label": "Battery", "element_type": "StaticText", "frame": {"max_y": 140}});
    let mut steps = open_page("Battery", &title, None);
    steps.push(json!({"type": "pause", "seconds": 1.5}));
    steps.push(with(&switch, json!({"type": "scroll_to", "max_swipes": 6})));
    steps.push(with(&switch, json!({"type": "set_switch", "on": on})));
    in_settings(steps)
}

/// The actions with each condition step replaced by its Settings steps and an `activate` back to the app under
/// test; and for each the 1-based step it came from.
pub fn expand(actions: &[Value], return_app: Option<&str>) -> Result<(Vec<Value>, Vec<usize>)> {
    let (mut expanded, mut origin) = (Vec::new(), Vec::new());
    for (i, action) in actions.iter().enumerate() {
        let kind = action["type"].as_str().unwrap_or_default();
        let mut steps = match kind {
            "network_condition" => network_steps(network_value(action)?),
            "low_power" => low_power_steps(low_power_value(action)?),
            _ => {
                expanded.push(action.clone());
                origin.push(i + 1);
                continue;
            }
        };
        let back = action.get("return_to").map_or(return_app, Value::as_str).filter(|b| !b.is_empty());
        if let Some(back) = back {
            steps.push(json!({"type": "activate", "app": back}));
        }
        for mut step in steps {
            step["via"] = json!(kind);
            expanded.push(step);
            origin.push(i + 1);
        }
    }
    Ok((expanded, origin))
}

/// What these actions leave switched on; null for what they switch off.
pub fn requested(actions: &[Value]) -> Result<Map<String, Value>> {
    let mut state = Map::new();
    for action in actions {
        match action["type"].as_str() {
            Some("network_condition") => {
                let profile = network_value(action)?;
                state.insert("network".into(), if profile == "off" { Value::Null } else { json!(profile) });
            }
            Some("low_power") => {
                state.insert("low_power".into(), if low_power_value(action)? { json!(true) } else { Value::Null });
            }
            _ => {}
        }
    }
    Ok(state)
}

/// Everything off.
pub fn nothing() -> Map<String, Value> {
    Map::from_iter([("network".into(), Value::Null), ("low_power".into(), Value::Null)])
}

pub fn cleanup_steps(active: &Map<String, Value>, return_app: Option<&str>) -> Vec<Value> {
    let mut actions = Vec::new();
    if on(active, "network") {
        actions.push(json!({"type": "network_condition", "profile": "off"}));
    }
    if on(active, "low_power") {
        actions.push(json!({"type": "low_power", "on": false}));
    }
    expand(&actions, return_app).map(|(steps, _)| steps).unwrap_or_default()
}

fn on(state: &Map<String, Value>, key: &str) -> bool {
    state.get(key).is_some_and(truthy)
}

fn state_path(cache: &Path, udid: &str) -> PathBuf {
    cache.join(format!("conditions-{udid}.json"))
}

pub fn load(cache: &Path, udid: &str) -> Map<String, Value> {
    let text = std::fs::read(state_path(cache, udid)).unwrap_or_default();
    serde_json::from_slice(&text).unwrap_or_default()
}

/// Merges a change (null clears a key) into the iPhone's state.
pub fn remember(cache: &Path, udid: &str, change: Map<String, Value>) -> Result<()> {
    let mut state = load(cache, udid);
    state.extend(change);
    state.retain(|_, v| truthy(v));
    let path = state_path(cache, udid);
    if state.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    let written = std::fs::create_dir_all(cache).and_then(|()| std::fs::write(&path, format!("{}\n", Value::Object(state))));
    written.map_err(|e| format!("{}: {e}", path.display()))
}

/// How much longer a request may take in this state: Network Link Conditioner shapes the runner's USB link too.
pub fn slowdown(state: &Map<String, Value>) -> f64 {
    match state.get("network").and_then(Value::as_str) {
        None | Some("") => 1.0,
        Some("Edge" | "Very Bad Network") => 8.0,
        Some("3G") => 5.0,
        Some("High Latency DNS") => 2.0,
        Some(_) => 3.0,
    }
}

pub fn describe(state: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    if let Some(profile) = state.get("network").filter(|p| truthy(p)) {
        parts.push(format!("network={}", shown(profile)));
    }
    if on(state, "low_power") {
        parts.push("low_power=on".into());
    }
    parts.join(",")
}

/// Seconds these steps may take: each one's timeout (6 by default) and pauses.
pub fn seconds(actions: &[Value]) -> f64 {
    actions.iter().map(|a| number(&a["timeout"]).unwrap_or(6.0) + number(&a["seconds"]).unwrap_or(0.0)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn values_are_read_as_meant() {
        assert_eq!(network_value(&json!({"profile": "very bad network"})), Ok("Very Bad Network"));
        for off in ["off", "none", "OFF", ""] {
            assert_eq!(network_value(&json!({"profile": off})), Ok("off"));
        }
        assert!(network_value(&json!({"profile": "5G"})).unwrap_err().contains("not a Network Link Conditioner preset"));
        assert!(network_value(&json!({"profile": "100% Loss"})).unwrap_err().contains("cuts the USB link"));
        assert_eq!(low_power_value(&json!({"on": true})), Ok(true));
        assert_eq!(low_power_value(&json!({"value": "off"})), Ok(false));
        assert!(low_power_value(&json!({})).unwrap_err().contains("low_power needs"));
    }

    #[test]
    fn network_steps_open_the_page_then_pick_the_profile_and_switch() {
        let steps = network_steps("Edge");
        assert_eq!(steps[0], json!({"type": "launch", "app": SETTINGS}));
        assert_eq!(steps[1]["type"], "pause");
        let labels: Vec<_> = steps.iter().filter(|s| s["optional"] == true).map(|s| s["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Developer", "Developer", "Network Link Conditioner", "Network Link Conditioner"]);
        let n = steps.len();
        assert_eq!(steps[n - 3], json!({"type": "wait", "label": "Enable", "element_type": "Switch", "timeout": 6, "app": SETTINGS}));
        assert_eq!(steps[n - 2], json!({"type": "tap_label", "label": "Edge", "element_type": "Cell", "app": SETTINGS}));
        assert_eq!(steps[n - 1]["on"], true);
        let off = network_steps("off");
        assert!(off.iter().all(|s| s["element_type"] != "Cell"));
        assert_eq!(off.last().unwrap()["on"], false);
        assert_eq!(low_power_steps(true).last().unwrap()["label"], "Low Power Mode");
    }

    #[test]
    fn expanded_steps_know_the_step_they_came_from() {
        let actions = [
            json!({"type": "wait", "label": "A"}),
            json!({"type": "low_power", "on": true, "return_to": "com.other"}),
            json!({"type": "tap_label", "label": "B"}),
        ];
        let (steps, origin) = expand(&actions, Some("com.example.app")).unwrap();
        let n = steps.len();
        assert_eq!((&steps[0], &steps[n - 1]), (&actions[0], &actions[2]));
        assert_eq!(steps[n - 2], json!({"type": "activate", "app": "com.other", "via": "low_power"}));
        assert_eq!((origin[0], origin[n - 1]), (1, 3));
        assert!(origin[1..n - 1].iter().all(|o| *o == 2) && steps[1..n - 1].iter().all(|s| s["via"] == "low_power"));
    }

    #[test]
    fn what_is_on_is_remembered_until_it_is_off() {
        assert!(requested(&[json!({"type": "wait"})]).unwrap().is_empty());
        let both = [
            json!({"type": "network_condition", "profile": "3G"}),
            json!({"type": "network_condition", "profile": "off"}),
            json!({"type": "low_power", "on": true}),
        ];
        assert_eq!(requested(&both).unwrap(), state(json!({"network": null, "low_power": true})));
        let dir = std::env::temp_dir().join(format!("anytap-conditions-{}", std::process::id()));
        remember(&dir, "U", state(json!({"network": "3G"}))).unwrap();
        remember(&dir, "U", state(json!({"low_power": true}))).unwrap();
        assert_eq!(describe(&load(&dir, "U")), "network=3G,low_power=on");
        remember(&dir, "U", nothing()).unwrap();
        assert!(!state_path(&dir, "U").exists() && load(&dir, "U").is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_switches_off_only_what_is_on() {
        let steps = cleanup_steps(&state(json!({"network": "3G"})), Some("com.example.app"));
        let n = steps.len();
        assert_eq!((&steps[n - 2]["on"], &steps[n - 2]["label"]), (&json!(false), &json!("Enable")));
        assert_eq!(steps[n - 1]["app"], "com.example.app");
        assert!(cleanup_steps(&Map::new(), None).is_empty());
    }

    #[test]
    fn a_slower_network_gives_requests_more_time() {
        for (on, times) in [(json!({}), 1.0), (json!({"low_power": true}), 1.0), (json!({"network": "3G"}), 5.0),
            (json!({"network": "Edge"}), 8.0), (json!({"network": "LTE"}), 3.0)]
        {
            assert_eq!(slowdown(&state(on)), times);
        }
        assert_eq!(seconds(&[json!({"type": "wait"}), json!({"timeout": "2", "seconds": 1.5})]), 9.5);
    }
}
