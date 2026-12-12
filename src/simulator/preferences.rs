//! UserDefaults a flow seeds, and puts back.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::proc;
use crate::phone::Result;

fn write(udid: &str, domain: &str, key: &str, value: &Value) -> Result<()> {
    let spawn = ["xcrun", "simctl", "spawn", udid, "defaults"];
    if value.is_null() {
        let mut args = spawn.to_vec();
        args.extend(["delete", domain, key]);
        return proc::run(&args).map(|_| ());
    }
    let json_data = value.as_object().filter(|m| m.len() == 1).and_then(|m| m.get("$json_data"));
    let (flag, text) = match value {
        Value::Bool(b) => ("-bool", b.to_string()),
        Value::Number(n) => (if n.is_f64() { "-float" } else { "-int" }, n.to_string()),
        Value::String(s) => ("-string", s.clone()),
        _ => match json_data {
            Some(data) => ("-data", data.to_string().bytes().map(|b| format!("{b:02x}")).collect()),
            None => return Err(format!("unsupported preference type for '{key}'")),
        },
    };
    let mut args = spawn.to_vec();
    args.extend(["write", domain, key, flag, &text]);
    proc::command(&args).map(|_| ())
}

/// The plist the installed app keeps its own UserDefaults in: what is there wins over the domain `defaults` writes.
fn own_plist(udid: &str, bundle: &str) -> Option<PathBuf> {
    let found = proc::run(&["xcrun", "simctl", "get_app_container", udid, bundle, "data"]).ok()?;
    let container = found.out.trim();
    if found.code != 0 || container.is_empty() {
        return None;
    }
    let path = PathBuf::from(container).join("Library/Preferences").join(format!("{bundle}.plist"));
    path.is_file().then_some(path)
}

/// A value as the piece of XML `defaults write` takes.
fn fragment(value: &plist::Value) -> Option<String> {
    let mut xml = Vec::new();
    value.to_writer_xml(&mut xml).ok()?;
    let xml = String::from_utf8(xml).ok()?;
    let inner = xml.split_once("<plist version=\"1.0\">")?.1;
    Some(inner.rsplit_once("</plist>")?.0.trim().to_owned())
}

/// Seeds `preferences` (null takes one away). The app's own plist is changed only with `record`, which is given what
/// it held before anything is written.
pub(super) fn set(
    udid: &str,
    bundle: &str,
    preferences: &Map<String, Value>,
    stop_app: bool,
    record: Option<&mut dyn FnMut(Value)>,
) -> Result<()> {
    if preferences.is_empty() {
        return Ok(());
    }
    let mut known = None;
    if let Some(record) = record
        && let Some(own) = own_plist(udid, bundle)
    {
        let own = own.to_string_lossy().into_owned();
        if stop_app {
            // A running copy would write its own values back.
            proc::run(&["xcrun", "simctl", "terminate", udid, bundle])?;
        }
        let exported = proc::run(&["xcrun", "simctl", "spawn", udid, "defaults", "export", &own, "-"])?;
        let current = plist::Value::from_reader(std::io::Cursor::new(exported.out)).ok().filter(|_| exported.code == 0);
        if let Some(current) = current.as_ref().and_then(plist::Value::as_dictionary) {
            let before = |key: &String| current.get(key).and_then(fragment).map_or(Value::Null, |x| json!(x));
            record(preferences.keys().map(|k| (k.clone(), before(k))).collect::<Map<_, _>>().into());
            known = Some(own);
        }
    }
    for (key, value) in preferences {
        write(udid, bundle, key, value)?;
        if let Some(own) = &known {
            write(udid, own, key, value)?;
        }
    }
    Ok(())
}

/// Takes seeded keys away; in the app's own plist, only the ones `before` tells of, back to what it says.
pub(super) fn delete(udid: &str, bundle: &str, keys: &[String], before: Option<&Value>) {
    let before = before.and_then(Value::as_object).filter(|b| !b.is_empty());
    let own = before.and_then(|_| own_plist(udid, bundle)).map(|p| p.to_string_lossy().into_owned());
    for key in keys {
        let _ = proc::run(&["xcrun", "simctl", "spawn", udid, "defaults", "delete", bundle, key]);
        let (Some(own), Some(old)) = (&own, before.and_then(|b| b.get(key))) else { continue };
        let _ = match old.as_str() {
            Some(xml) => proc::run(&["xcrun", "simctl", "spawn", udid, "defaults", "write", own, key, xml]),
            None => proc::run(&["xcrun", "simctl", "spawn", udid, "defaults", "delete", own, key]),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPORT: &str = "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>seen</key><true/></dict></plist>";

    /// An app with its own plist, which exports as `export`.
    fn app(name: &str, export: &'static str) -> PathBuf {
        let container = std::env::temp_dir().join(format!("anytap-{name}-{}", std::process::id()));
        let dir = container.join("Library/Preferences");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.b.plist"), "").unwrap();
        let said = container.clone();
        proc::tests::fake(move |args| {
            let out = match args[2].as_str() {
                "get_app_container" => said.to_string_lossy().into_owned(),
                _ if args.get(5).is_some_and(|a| a == "export") => export.into(),
                _ => String::new(),
            };
            Ok(proc::Output { out, ..Default::default() })
        });
        container
    }

    /// The `defaults` calls since, without the plist's folder.
    fn defaults(container: &std::path::Path) -> Vec<String> {
        let all =
            proc::tests::calls().into_iter().filter(|c| c.get(4).is_some_and(|a| a == "defaults") && c[5] != "export");
        all.map(|c| {
            c[5..]
                .join(" ")
                .replace(&*container.to_string_lossy(), "OWN")
                .replace("OWN/Library/Preferences/a.b.plist", "OWN")
        })
        .collect()
    }

    #[test]
    fn a_kept_app_is_seeded_in_its_own_plist_and_put_back() {
        let container = app("seeded", EXPORT);
        let wanted = json!({"new": 3, "seen": null});
        let mut before = Value::Null;
        set("SIM", "a.b", wanted.as_object().unwrap(), true, Some(&mut |b| before = b)).unwrap();
        assert_eq!(before, json!({"new": null, "seen": "<true/>"}));
        assert_eq!(
            defaults(&container),
            ["write a.b new -int 3", "write OWN new -int 3", "delete a.b seen", "delete OWN seen"]
        );
        assert!(proc::tests::calls().iter().any(|c| c[2] == "terminate"));
        let container = app("seeded", EXPORT);
        delete("SIM", "a.b", &["new".into(), "seen".into(), "other".into()], Some(&before));
        assert_eq!(
            defaults(&container),
            ["delete a.b new", "delete OWN new", "delete a.b seen", "write OWN seen <true/>", "delete a.b other"]
        );
        std::fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn an_app_s_plist_is_left_alone_when_it_cannot_be_put_back() {
        let wanted = json!({"on": true, "name": "x"});
        let container = app("alone", "not a plist");
        let mut told = false;
        set("SIM", "a.b", wanted.as_object().unwrap(), false, Some(&mut |_| told = true)).unwrap();
        assert!(!told);
        assert_eq!(defaults(&container), ["write a.b name -string x", "write a.b on -bool true"]);
        let container = app("alone", EXPORT);
        set("SIM", "a.b", wanted.as_object().unwrap(), false, None).unwrap();
        delete("SIM", "a.b", &["on".into()], None);
        assert_eq!(defaults(&container).len(), 3);
        std::fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn data_is_seeded_as_json_and_other_types_are_refused() {
        proc::tests::fake(|_| Ok(proc::Output::default()));
        write("SIM", "a.b", "k", &json!({"$json_data": [1]})).unwrap();
        assert_eq!(proc::tests::calls()[0].last().unwrap(), "5b315d");
        assert!(write("SIM", "a.b", "k", &json!([1])).unwrap_err().contains("unsupported preference type for 'k'"));
        let list = plist::Value::Array(vec![plist::Value::String("a".into())]);
        assert!(fragment(&list).unwrap().starts_with("<array>"));
    }
}
