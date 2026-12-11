//! Checks before a request runs.

use serde_json::{Value, json};

use crate::phone::Result;

/// Words a step should not reach unless the agent chose that step alone: the later steps of a request run on a
/// guess about the screens in between.
const DESTRUCTIVE: &str = "delete|remove|erase|reset|pay|buy|purchase|subscribe|send|sign[ -]?out|log[ -]?out|unpair|forget|\
xóa|xoá|gỡ|đăng xuất|thanh toán|mua|gửi|đặt lại";
const GESTURES: [&str; 6] = ["tap_label", "tap_first", "tap_nearest", "long_press", "double_tap", "two_finger_tap"];

/// ANYTAP_<name>, or as the engines that need Xcode call it, FAST_<name>.
fn variable(name: &str) -> String {
    let get = |prefix: &str| std::env::var(format!("{prefix}_{name}")).ok();
    get("ANYTAP").or_else(|| get("FAST")).unwrap_or_default()
}

/// `deleteAccountButton`, `btn_delete` and `Sign-Out` read as words.
fn destructive(text: &str) -> bool {
    let mut spaced = String::new();
    let mut last = ' ';
    for c in text.chars() {
        if c.is_ascii_uppercase() && (last.is_ascii_lowercase() || last.is_ascii_digit()) {
            spaced.push(' ');
        }
        spaced.push(if "_-.".contains(c) { ' ' } else { c });
        last = c;
    }
    let own = variable("GUARD_WORDS");
    let own: String = own.split(',').map(str::trim).filter(|w| !w.is_empty()).map(|w| format!("|{}", regex::escape(w))).collect();
    regex::Regex::new(&format!(r"(?i)\b({DESTRUCTIVE}{own})\b")).is_ok_and(|re| re.is_match(&spaced))
}

pub fn check_actions(actions: &[Value]) -> Result<()> {
    for (i, action) in actions.iter().enumerate() {
        if !action.is_object() {
            return Err(format!("step {}: each action must be a JSON object", i + 1));
        }
        if action.get("expect").is_some_and(|e| !e.is_object()) {
            return Err(format!("step {}: expect must be a selector object, such as {{\"label\": \"About\"}}", i + 1));
        }
    }
    Ok(())
}

/// The first destructive-looking gesture among several steps that does not say `"confirm": true`.
pub fn risky_step(actions: &[Value]) -> Option<(usize, String)> {
    if actions.len() < 2 && variable("GUARD_SINGLE") != "1" {
        return None;
    }
    actions.iter().enumerate().find_map(|(i, a)| {
        let kind = a["type"].as_str().unwrap_or_default();
        if !GESTURES.contains(&kind) || a["confirm"] == true {
            return None;
        }
        let selector = if kind == "tap_nearest" { &a["target"] } else { a };
        ["label", "label_contains", "id"]
            .iter()
            .filter_map(|k| selector[*k].as_str())
            .find(|t| destructive(t))
            .map(|t| (i + 1, t.to_owned()))
    })
}

/// optional_permission_labels: button labels, or {"title_contains": "track", "tap": "Deny"}.
pub fn prompt_entries(entries: &Value) -> Result<Vec<Value>> {
    let list = entries.as_array().ok_or("optional_permission_labels must be a list")?;
    for e in list {
        let named = |k: &str| e[k].as_str().is_some_and(|s| !s.is_empty());
        if !e.is_string() && !(e.is_object() && named("title_contains") && named("tap")) {
            return Err(format!("prompt entry {e} is neither a label nor a rule with title_contains and tap"));
        }
    }
    Ok(list.clone())
}

pub fn parse_prompt_labels(text: &str) -> Result<Vec<Value>> {
    if text.trim_start().starts_with('[') {
        let parsed: Value = serde_json::from_str(text).map_err(|e| format!("--prompt-labels is not JSON: {e}"))?;
        return prompt_entries(&parsed);
    }
    Ok(text.split(',').map(str::trim).filter(|l| !l.is_empty()).map(|l| json!(l)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destructive_step_among_several_needs_a_confirm() {
        let wait = json!({"type": "wait"});
        let tap = |id: &str| json!({"type": "tap_label", "id": id});
        for id in ["deleteAccountButton", "btn_delete", "Sign-Out", "Xoá hết"] {
            assert_eq!(risky_step(&[wait.clone(), tap(id)]), Some((2, id.into())));
        }
        assert_eq!(risky_step(&[wait.clone(), tap("Payload")]), None);
        assert_eq!(risky_step(&[tap("Delete")]), None);
        let sure = json!({"type": "tap_label", "label": "Delete", "confirm": true});
        assert_eq!(risky_step(&[wait.clone(), sure]), None);
        let near = json!({"type": "tap_nearest", "target": {"label": "Remove"}, "anchor": {"label": "x"}});
        assert_eq!(risky_step(&[wait, near]), Some((2, "Remove".into())));
    }

    #[test]
    fn prompts_are_labels_or_rules() {
        assert_eq!(parse_prompt_labels("Allow, Don't"), Ok(vec![json!("Allow"), json!("Don't")]));
        assert!(parse_prompt_labels(r#"[{"title_contains":"x"}]"#).is_err());
        assert!(prompt_entries(&json!("Allow")).is_err());
    }
}
