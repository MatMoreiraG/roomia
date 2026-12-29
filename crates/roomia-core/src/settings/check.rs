use super::*;

pub(super) fn parse_text(bytes: &[u8]) -> Result<Map<String, Value>> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(root)) => Ok(root),
        Ok(_) => anyhow::bail!("the file must hold one JSON object ({{ ... }})"),
        Err(error) => anyhow::bail!(
            "line {} column {}: {}",
            error.line(),
            error.column(),
            // serde_json appends " at line L column C"; it is already in front.
            error
                .to_string()
                .split(" at line ")
                .next()
                .unwrap_or_default()
        ),
    }
}

/// Older files hold `call_defaults`, a default model and effort per account, and
/// `above_default.<agent>.model|effort`. Each default becomes a `direct` mark where the account
/// has none for it, and the old keys are dropped.
pub(super) fn convert_old_defaults(root: &mut Map<String, Value>) {
    if let Some(Value::Object(accounts)) = root.remove("call_defaults") {
        for (account, entry) in &accounts {
            let list = |key: &str| {
                let rows = entry.get(key).and_then(Value::as_array);
                rows.into_iter().flatten().filter_map(Value::as_str)
            };
            let models = entry
                .get("model")
                .and_then(Value::as_str)
                .into_iter()
                .chain(list("models"))
                .chain(list("approved_models"));
            for model in models {
                // `provider/model#variant` marks the model.
                let id = model.split_once('#').map_or(model, |(id, _)| id);
                add_direct_mark(root, account, "models", id);
            }
            if let Some(effort) = entry.get("effort").and_then(Value::as_str) {
                add_direct_mark(root, account, "efforts", effort);
            }
        }
    }
    if let Some(Value::Object(above)) = root.get_mut("above_default") {
        above.retain(|_, entry| {
            let Value::Object(kinds) = entry else {
                return true;
            };
            let old = kinds.remove("model").is_some() | kinds.remove("effort").is_some();
            !(old && kinds.is_empty())
        });
        if above.is_empty() {
            root.remove("above_default");
        }
    }
}

/// Marks `id` direct for `account` unless it has a mark. A `model_permissions` of another shape
/// is left for [`check`] to report.
fn add_direct_mark(root: &mut Map<String, Value>, account: &str, kind: &str, id: &str) {
    if account.trim().is_empty() || id.trim().is_empty() {
        return;
    }
    let mut table = root;
    for key in ["model_permissions", "accounts", account, kind] {
        let entry = table
            .entry(key.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(next) = entry else {
            return;
        };
        table = next;
    }
    table
        .entry(id.to_owned())
        .or_insert_with(|| ModelPermission::Direct.as_str().into());
}

/// Checks every known key in `root` and reads it into [`Settings`]. Returns the settings and the
/// unknown keys.
pub(super) fn check(root: &Map<String, Value>) -> Result<(Settings, Vec<String>), String> {
    for field in FIELDS {
        let mut parts = field.key.split('.');
        let section = parts.next().unwrap_or_default();
        if parts.next().is_some()
            && let Some(value) = root.get(section)
            && !value.is_object()
        {
            return Err(format!("{section} must be an object ({{ ... }})"));
        }
        if let Some(value) = get(root, field.key) {
            // `render.gpu` keeps a word an older version wrote: it loads as it is and the app
            // shows it as Other. `set` still refuses a word outside the list.
            if field.key != "render.gpu" {
                check_value(field, value)?;
            }
        }
    }
    for field in FLOAT_FIELDS {
        let mut parts = field.key.split('.');
        let section = parts.next().unwrap_or_default();
        if parts.next().is_some()
            && let Some(value) = root.get(section)
            && !value.is_object()
        {
            return Err(format!("{section} must be an object ({{ ... }})"));
        }
        if let Some(value) = get(root, field.key) {
            check_float_value(field, value)?;
        }
    }
    if let Some(chairs) = root.get("chairs") {
        let Some(table) = chairs.as_object() else {
            return Err("chairs must be an object ({ ... })".into());
        };
        for (agent, value) in table {
            let valid = value
                .as_u64()
                .and_then(|cap| usize::try_from(cap).ok())
                .is_some_and(|cap| cap > 0);
            if !valid {
                return Err(format!("chairs.{agent} must be a positive whole number"));
            }
        }
    }
    if let Some(above) = root.get("above_default") {
        let Some(table) = above.as_object() else {
            return Err("above_default must be an object ({ ... })".into());
        };
        for (agent, value) in table {
            let Some(entry) = value.as_object() else {
                return Err(format!("above_default.{agent} must be an object"));
            };
            for (kind, value) in entry {
                if !ABOVE_KINDS.contains(&kind.as_str()) {
                    return Err(format!("above_default.{agent}.{kind} is not a setting"));
                }
                check_above_value(&format!("above_default.{agent}.{kind}"), value)?;
            }
        }
    }
    if let Some(permissions) = root.get("model_permissions") {
        check_model_permissions(permissions)?;
    }
    if let Some(models) = get(root, "statusline.default_models") {
        let Some(table) = models.as_object() else {
            return Err("statusline.default_models must be an object ({ ... })".into());
        };
        for (agent, value) in table {
            if !value.is_string() {
                return Err(format!("statusline.default_models.{agent} must be text"));
            }
        }
    }
    if let Some(hidden) = get(root, HIDDEN_ROOMS_KEY) {
        check_hidden_rooms(hidden)?;
    }
    let settings: Settings =
        serde_json::from_value(Value::Object(root.clone())).map_err(|error| error.to_string())?;
    let mut unknown = Vec::new();
    for (key, value) in root {
        if key == "chairs"
            || key == "above_default"
            || key == "model_permissions"
            || FIELDS.iter().any(|field| field.key == key)
        {
            continue;
        }
        match value {
            Value::Object(table) if is_known_section(key) => unknown.extend(
                table
                    .keys()
                    .map(|sub| format!("{key}.{sub}"))
                    .filter(|full| !is_known_key(full)),
            ),
            _ => unknown.push(key.clone()),
        }
    }
    Ok((settings, unknown))
}

fn check_model_permissions(value: &Value) -> Result<(), String> {
    let Some(table) = value.as_object() else {
        return Err("model_permissions must be an object ({ ... })".into());
    };
    if let Some(key) = table.keys().find(|key| *key != "accounts") {
        return Err(format!("model_permissions.{key} is not a setting"));
    }
    let Some(accounts) = table.get("accounts").and_then(Value::as_object) else {
        return Err("model_permissions.accounts must be an object ({ ... })".into());
    };
    for (account, entry) in accounts {
        let path = format!("model_permissions.accounts.{account}");
        let Some(entry) = entry.as_object() else {
            return Err(format!("{path} must be an object"));
        };
        for (key, marks) in entry {
            if key != "models" && key != "efforts" {
                return Err(format!("{path}.{key} is not a setting"));
            }
            let Some(marks) = marks.as_object() else {
                return Err(format!("{path}.{key} must be an object"));
            };
            for (id, mark) in marks {
                if !matches!(mark.as_str(), Some("blocked" | "ask" | "direct")) {
                    return Err(format!(
                        "{path}.{key}.{id} must be \"blocked\", \"ask\" or \"direct\""
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn check_value(field: &Field, value: &Value) -> Result<(), String> {
    let key = field.key;
    match field.kind {
        Kind::Bool if !value.is_boolean() => Err(format!("{key} must be true or false")),
        Kind::Number { min, max, .. } => match value.as_u64() {
            Some(number) if (min..=max).contains(&number) => Ok(()),
            _ => Err(format!("{key} must be a whole number from {min} to {max}")),
        },
        Kind::Choice(words) => match value.as_str() {
            Some(word) if words.contains(&word) => Ok(()),
            _ => Err(format!("{key} must be one of {}", words.join(", "))),
        },
        Kind::Text => match value.as_str() {
            None if value.is_null() && is_nullable_text(key) => Ok(()),
            None => Err(format!("{key} must be text")),
            Some(text) if key == "startup.room" => check_room(text),
            Some(text) if key == "profile.default" => check_profile_name(text),
            Some(text) if key == "editor.command" || key == "project_editor" => {
                check_editor_command(text).map_err(|error| error.replacen("editor.command", key, 1))
            }
            Some(text)
                if key == THEME_FILE_KEY && !text.is_empty() && !is_theme_file_name(text) =>
            {
                Err(format!(
                    "{key} must be a .toml filename in the themes folder"
                ))
            }
            Some(_) => Ok(()),
        },
        Kind::Bool => Ok(()),
    }
}

pub fn is_theme_file_name(name: &str) -> bool {
    let path = Path::new(name);
    !name.contains('\0')
        && path.file_name() == Some(path.as_os_str())
        && path.extension().is_some_and(|ext| ext == "toml")
}

/// The theme files offered beside `default` (the default theme file), from its `themes` folder,
/// in display order.
pub fn theme_files(default: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(default.with_file_name("themes")) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            (is_theme_file_name(&name) && entry.path().is_file()).then_some(name)
        })
        .collect();
    files.sort_unstable_by(|left, right| file_label(left).cmp(file_label(right)));
    files
}

/// A theme file's name as shown: without `.toml`.
pub fn file_label(name: &str) -> &str {
    name.strip_suffix(".toml").unwrap_or(name)
}

/// The check before a write of hardware.toml. Its reader is lenient (a bad value warns and keeps
/// the default), so only text that is not TOML is refused.
pub fn check_hardware_text(text: &str) -> Result<(), String> {
    toml::from_str::<toml::Table>(text)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The value typed for the hardware.toml key `key` (a [`PERFORMANCE`] row), as the file holds it.
pub fn hardware_value(key: &str, text: &str) -> Result<toml_edit::Value, String> {
    let row = PERFORMANCE
        .iter()
        .find(|row| row.key == key)
        .ok_or_else(|| {
            let keys: Vec<&str> = PERFORMANCE.iter().map(|row| row.key).collect();
            format!(
                "no hardware setting {key}; the keys are {}",
                keys.join(", ")
            )
        })?;
    let value = parse_row_text(row.kind, text).map_err(|error| {
        let wanted = match error {
            TextError::Whole => "a whole number",
            TextError::Decimal => "a number",
            TextError::Toggle => "true or false",
        };
        format!("{key} must be {wanted}")
    })?;
    // The app's dropdown only offers these words.
    if let RowKind::Choice(words) = row.kind
        && !value.as_str().is_some_and(|word| words.contains(&word))
    {
        return Err(format!("{key} must be one of {}", words.join(", ")));
    }
    Ok(match value {
        Value::Bool(flag) => flag.into(),
        Value::Number(number) => match number.as_u64() {
            Some(whole) => i64::try_from(whole).unwrap_or(i64::MAX).into(),
            None => number.as_f64().unwrap_or_default().into(),
        },
        other => other.as_str().unwrap_or_default().into(),
    })
}

/// A light check of the editor template, so a save refuses what the app could never run: an
/// unclosed quote or an unknown `{placeholder}`. The app splits the template itself.
fn check_editor_command(text: &str) -> Result<(), String> {
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '"' | '\'') => quote = Some(ch),
            (Some(open), ch) if ch == open => quote = None,
            // Inside double quotes `\"` and `\\` are escapes.
            (Some('"'), '\\') if matches!(chars.peek(), Some('"' | '\\')) => {
                chars.next();
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("editor.command has a quote that is never closed".into());
    }
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}') else {
            return Err("editor.command has a `{` without a closing `}`".into());
        };
        let name = &rest[start + 1..start + end];
        if !matches!(name, "file" | "line" | "col") {
            return Err(format!(
                "editor.command has an unknown placeholder {{{name}}}; use {{file}}, {{line}} or {{col}}"
            ));
        }
        rest = &rest[start + end + 1..];
    }
    if !text.trim().is_empty() && !text.contains("{file}") {
        return Err("editor.command needs {file}, or leave it empty for the default app".into());
    }
    Ok(())
}

fn is_nullable_text(key: &str) -> bool {
    matches!(
        key,
        "posture.leader"
            | "posture.conserve"
            | "posture.balanced"
            | "posture.spend"
            | "posture.unknown"
    )
}

pub(super) fn check_float_value(field: &FloatField, value: &Value) -> Result<(), String> {
    let key = field.key;
    let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
        return Err(format!("{key} must be a number"));
    };
    if number < field.min {
        return Err(format!("{key} must be at least {}", field.min));
    }
    if let Some(max) = field.max
        && number > max
    {
        return Err(format!("{key} must be from {} to {max}", field.min));
    }
    Ok(())
}

fn check_profile_name(text: &str) -> Result<(), String> {
    if crate::profile::valid_name(text) {
        Ok(())
    } else {
        Err(
            "profile.default must be a valid profile name (lowercase letters, digits, - and _)"
                .into(),
        )
    }
}

fn check_room(text: &str) -> Result<(), String> {
    if matches!(text, "none" | "last") || Path::new(text).is_absolute() {
        Ok(())
    } else {
        Err("startup.room must be none, last or an absolute folder path".into())
    }
}

pub(super) fn get<'a>(root: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    let (section, rest) = match key.split_once('.') {
        Some((section, rest)) => (section, Some(rest)),
        None => (key, None),
    };
    let value = root.get(section)?;
    match rest {
        None => Some(value),
        Some(rest) => get(value.as_object()?, rest),
    }
}

pub(super) fn insert(root: &mut Map<String, Value>, key: &str, value: Value) -> Result<(), String> {
    match key.split_once('.') {
        None => {
            root.insert(key.to_owned(), value);
            Ok(())
        }
        Some((section, rest)) => {
            let entry = root
                .entry(section.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            match entry {
                Value::Object(table) => insert(table, rest, value),
                _ => Err(format!("{section} must be an object ({{ ... }})")),
            }
        }
    }
}

/// Removes a key, and the tables it leaves empty.
pub(super) fn remove(root: &mut Map<String, Value>, key: &str) {
    match key.split_once('.') {
        None => {
            root.remove(key);
        }
        Some((section, rest)) => {
            if let Some(Value::Object(table)) = root.get_mut(section) {
                remove(table, rest);
                if table.is_empty() {
                    root.remove(section);
                }
            }
        }
    }
}

/// Removes `model_permissions.accounts.<account>.<kind>.<id>` without splitting on `.`,
/// pruning any tables left empty.
pub(super) fn remove_permission(
    root: &mut Map<String, Value>,
    account: &str,
    kind: &str,
    id: &str,
) -> bool {
    let Some(Value::Object(perms)) = root.get_mut("model_permissions") else {
        return false;
    };
    let Some(Value::Object(accounts)) = perms.get_mut("accounts") else {
        return false;
    };
    let Some(Value::Object(entry)) = accounts.get_mut(account) else {
        return false;
    };
    let Some(Value::Object(table)) = entry.get_mut(kind) else {
        return false;
    };
    if table.remove(id).is_none() {
        return false;
    }
    if table.is_empty() {
        entry.remove(kind);
    }
    if entry.is_empty() {
        accounts.remove(account);
    }
    if accounts.is_empty() {
        perms.remove("accounts");
    }
    if perms.is_empty() {
        root.remove("model_permissions");
    }
    true
}

pub(super) fn to_toml(value: &Value) -> Option<toml::Value> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(flag) => toml::Value::Boolean(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(whole) => toml::Value::Integer(whole),
            None => toml::Value::Float(number.as_f64()?),
        },
        Value::String(text) => toml::Value::String(text.clone()),
        Value::Array(items) => toml::Value::Array(items.iter().filter_map(to_toml).collect()),
        Value::Object(table) => toml::Value::Table(
            table
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), to_toml(value)?)))
                .collect(),
        ),
    })
}

pub(super) fn from_toml(value: toml::Value) -> Result<Value> {
    Ok(match value {
        toml::Value::String(text) => Value::String(text),
        toml::Value::Integer(number) => Value::from(number),
        toml::Value::Float(number) => Value::Number(
            serde_json::Number::from_f64(number).context("non-finite numbers have no JSON form")?,
        ),
        toml::Value::Boolean(flag) => Value::Bool(flag),
        toml::Value::Datetime(date) => Value::String(date.to_string()),
        toml::Value::Array(items) => {
            Value::Array(items.into_iter().map(from_toml).collect::<Result<_>>()?)
        }
        toml::Value::Table(table) => Value::Object(
            table
                .into_iter()
                .map(|(key, value)| Ok((key, from_toml(value)?)))
                .collect::<Result<_>>()?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::test_support::*;
    use super::*;

    #[test]
    fn hardware_values_are_checked_like_the_app_rows() {
        let value = |key, text| super::hardware_value(key, text).map(|value| value.to_string());
        assert_eq!(value("level", "max"), Ok("\"max\"".to_owned()));
        assert_eq!(value("custom.graph.label_limit", "42"), Ok("42".to_owned()));
        assert_eq!(
            value("custom.motion.animations", "false"),
            Ok("false".to_owned())
        );
        for (key, text) in [
            ("level", "ultra"),
            ("custom.graph.label_limit", "-1"),
            ("custom.motion.animations", "yes"),
            ("no.such", "1"),
        ] {
            assert!(value(key, text).is_err(), "{key} {text}");
        }
    }

    #[test]
    fn editor_command_is_checked_on_read_and_on_save() {
        assert_eq!(Settings::default().editor.command, "");
        let (_dir, path) = file(r#"{"editor": {"command": "code -g {file}:{line}"}}"#);
        let loaded = SettingsFile::load(&path).unwrap();
        assert_eq!(loaded.settings().editor.command, "code -g {file}:{line}");
        assert!(loaded.unknown().is_empty());
        for good in ["", "ed {file}", r#"ed --t "a \" b" '{file}' ;x"#] {
            assert_eq!(check_editor_command(good), Ok(()), "{good}");
        }
        for (bad, why) in [
            (r#"ed "{file}"#, "never closed"),
            ("ed {file", "without a closing"),
            ("ed {path}", "unknown placeholder"),
            ("ed --wait", "needs {file}"),
        ] {
            let error = check_editor_command(bad).unwrap_err();
            assert!(error.contains(why), "{bad}: {error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let mut file = SettingsFile::load(&dir.path().join(FILE_NAME)).unwrap();
        assert!(file.set("editor.command", json!("ed {path}")).is_err());
        assert!(file.set("editor.command", json!("ed {file}")).is_ok());
    }

    #[test]
    fn old_default_models_and_efforts_become_direct_marks() {
        let old = r#"{"above_default": {"claude": {"model": "deny", "effort": "reason"},
                                        "codex": {"effort": "deny", "caps": "reason"}},
                      "call_defaults": {
                        "claude": {"model": "sonnet", "effort": "high", "approved_models": ["haiku"]},
                        "codex": {"model": "", "effort": ""},
                        "opencode": {"models": ["a/x", "b/y:free#high"]}}}"#;
        let (_dir, path) = file(old);
        let loaded = SettingsFile::load(&path).unwrap();
        assert!(loaded.unknown().is_empty());
        let marks = &loaded.settings().model_permissions;
        let direct = |ids: &[&str]| {
            ids.iter()
                .map(|id| ((*id).to_owned(), ModelPermission::Direct))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(marks["claude"].models, direct(&["haiku", "sonnet"]));
        assert_eq!(marks["claude"].efforts, direct(&["high"]));
        assert_eq!(marks["opencode"].models, direct(&["a/x", "b/y:free"]));
        // Empty text converts to nothing.
        assert!(!marks.contains_key("codex"));
        assert!(loaded.explicit("call_defaults").is_none());
        assert!(!loaded.settings().above_default.contains_key("claude"));
        assert_eq!(
            loaded.settings().above_modes("codex", "codex").caps,
            AboveDefault::Reason
        );
    }

    #[test]
    fn a_mark_wins_over_an_old_default_and_a_saved_conversion_stays() {
        let old = r#"{"call_defaults": {"claude": {"model": "sonnet", "effort": "high",
                                                  "approved_models": ["haiku", "opus"]}},
                      "model_permissions": {"accounts": {"claude": {
                        "models": {"sonnet": "blocked", "haiku": "ask"},
                        "efforts": {"high": "ask"}}}}}"#;
        let (_dir, path) = file(old);
        let mut loaded = SettingsFile::load(&path).unwrap();
        let settings = loaded.settings().clone();
        assert_eq!(
            settings.model_mark("claude", "sonnet"),
            ModelPermission::Blocked
        );
        assert_eq!(settings.model_mark("claude", "haiku"), ModelPermission::Ask);
        assert_eq!(settings.effort_mark("claude", "high"), ModelPermission::Ask);
        assert_eq!(
            settings.model_mark("claude", "opus"),
            ModelPermission::Direct
        );
        assert!(
            loaded
                .set("call_defaults.claude.model", json!("x"))
                .is_err()
        );
        loaded.set("poll.wake_ms", json!(500)).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("call_defaults"), "{saved}");
        let again = SettingsFile::load(&path).unwrap();
        assert_eq!(
            again.settings().model_permissions,
            settings.model_permissions
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }

    #[test]
    fn bad_values_are_refused_on_read_and_on_save() {
        for (text, wanted) in [
            (
                "{\"poll\": {\"room_ms\": \"fast\"}}",
                "poll.room_ms must be a whole number",
            ),
            ("{\"poll\": {\"room_ms\": 5}}", "from 200 to 600000"),
            ("{\"poll\": 3}", "poll must be an object"),
            (
                "{\"startup\": {\"tab\": \"plans\"}}",
                "leader, jobs, memory",
            ),
            (
                "{\"startup\": {\"room\": \"relative/dir\"}}",
                "absolute folder path",
            ),
            ("{\"close\": {\"confirm_running\": 1}}", "true or false"),
            (
                "{\"profile\": {\"default\": \"../bad\"}}",
                "valid profile name",
            ),
            ("{\"posture\": {\"spare_within\": 2.0}}", "from 0 to 1"),
            ("{\"chairs\": {\"codex\": 0}}", "positive whole number"),
            (
                "{\"chairs\": {\"codex\": \"two\"}}",
                "positive whole number",
            ),
            ("{\"statusline\": {\"keep_minutes\": -1}}", "at least 0"),
            (
                "{\"statusline\": {\"default_models\": {\"claude\": 1}}}",
                "must be text",
            ),
            ("{\"on_finish\": {\"leave_after\": -2}}", "at least 0"),
            (
                "{\"on_finish\": {\"verbosity\": \"verbose\"}}",
                "must be one of short, normal, full",
            ),
            (
                "{\"on_finish\": {\"report\": \"yes\"}}",
                "must be true or false",
            ),
            ("[1, 2]", "one JSON object"),
            ("{\"poll\": {\n  \"room_ms\": 1000,\n}", "line 3"),
        ] {
            let (_dir, path) = file(text);
            let error = format!("{:#}", SettingsFile::load(&path).unwrap_err());
            assert!(error.contains(wanted), "{text}: {error}");
        }
        let (_dir, path) = file("{}");
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(matches!(
            file.set("poll.room_ms", json!(-1)),
            Err(SaveError::Invalid(_))
        ));
        assert!(matches!(
            file.set("poll.nothing", json!(1)),
            Err(SaveError::Invalid(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn unknown_keys_inside_config_sections_are_reported_and_kept_on_save() {
        let (_dir, path) = file(
            r#"{"posture": {"mode": "balanced", "later": 1},
                "statusline": {"icons": "text", "future": true},
                "profile": {"default": "mine", "extra": "x"}}"#,
        );
        let mut file = SettingsFile::load(&path).unwrap();
        let mut unknown = file.unknown().to_vec();
        unknown.sort();
        assert_eq!(
            unknown,
            ["posture.later", "profile.extra", "statusline.future"]
        );
        file.set("profile.default", json!("other")).unwrap();
        file.set("posture.tight_used", json!(72.5)).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back["profile"], json!({"default": "other", "extra": "x"}));
        assert_eq!(
            back["posture"],
            json!({"mode": "balanced", "later": 1, "tight_used": 72.5})
        );
        assert_eq!(back["statusline"], json!({"icons": "text", "future": true}));
    }
}
