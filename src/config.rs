//! Persistent settings for the launcher and the injected AI Studio setup.

use std::{collections::HashSet, fs, io, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CONFIG_FILE_NAME: &str = "config.json";
pub const MAX_RECENT_WORKSPACES: usize = 10;
pub const DEFAULT_SYSTEM_INSTRUCTIONS: &str = include_str!("../system_instructions.txt");
pub const DEFAULT_FUNCTION_DECLARATIONS_JSON: &str = include_str!("../function_declarations.json");

/// User-editable settings persisted next to `webview_data`.
///
/// `#[serde(default)]` lets older or partially written files load missing
/// fields from [`Config::default`] instead of failing outright.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub recent_workspaces: Vec<String>,
    pub confirm_destructive: bool,
    pub notify_on_complete: bool,
    pub auto_inject_setup: bool,
    pub system_instructions: String,
    pub function_declarations_json: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            recent_workspaces: Vec::new(),
            confirm_destructive: true,
            notify_on_complete: true,
            auto_inject_setup: true,
            system_instructions: DEFAULT_SYSTEM_INSTRUCTIONS.to_owned(),
            function_declarations_json: DEFAULT_FUNCTION_DECLARATIONS_JSON.to_owned(),
        }
    }
}

impl Config {
    /// Loads `config.json`, falling back to defaults when the file is missing,
    /// unreadable, or structurally invalid.
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(contents) => match serde_json::from_str::<Self>(&contents) {
                Ok(mut config) => {
                    config.normalize();
                    config
                }
                Err(cause) => {
                    eprintln!(
                        "[config] Could not parse '{}': {cause}. Using default settings.",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(cause) => {
                eprintln!(
                    "[config] Could not read '{}': {cause}. Using default settings.",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// Persists the configuration as pretty-printed JSON.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|cause| {
                format!(
                    "cannot create config directory '{}': {cause}",
                    parent.display()
                )
            })?;
        }
        let mut contents = serde_json::to_string_pretty(self)
            .map_err(|cause| format!("cannot serialize configuration: {cause}"))?;
        contents.push('\n');
        fs::write(path, contents)
            .map_err(|cause| format!("cannot write '{}': {cause}", path.display()))
    }

    /// Removes empty/duplicate entries and enforces the recent-workspace cap.
    pub fn normalize(&mut self) {
        let mut seen = HashSet::new();
        self.recent_workspaces
            .retain(|workspace| !workspace.trim().is_empty() && seen.insert(workspace.clone()));
        self.recent_workspaces.truncate(MAX_RECENT_WORKSPACES);
    }

    /// Records a workspace as most recently used.
    pub fn record_recent(&mut self, workspace: &str) {
        self.recent_workspaces
            .retain(|existing| existing != workspace);
        self.recent_workspaces.insert(0, workspace.to_owned());
        self.recent_workspaces.truncate(MAX_RECENT_WORKSPACES);
    }

    /// Forgets a workspace. Returns true when it was present.
    pub fn remove_recent(&mut self, workspace: &str) -> bool {
        let before = self.recent_workspaces.len();
        self.recent_workspaces
            .retain(|existing| existing != workspace);
        self.recent_workspaces.len() != before
    }

    /// Validates both prompt editors before anything is persisted or injected.
    pub fn validate(&self) -> Result<(), String> {
        Self::validate_function_declarations_json(&self.function_declarations_json)
    }

    /// Function declarations must be a JSON array of objects with unique,
    /// non-empty `name` strings. The remaining schema is intentionally free-form
    /// so new Google AI Studio schema features can be used without a Rust update.
    pub fn validate_function_declarations_json(input: &str) -> Result<(), String> {
        let value: Value = serde_json::from_str(input)
            .map_err(|cause| format!("Function Declarations JSON is invalid: {cause}"))?;
        let Some(declarations) = value.as_array() else {
            return Err("Function Declarations JSON must be a top-level array".to_owned());
        };

        let mut names = HashSet::new();
        for (index, declaration) in declarations.iter().enumerate() {
            let Some(object) = declaration.as_object() else {
                return Err(format!(
                    "Function declaration #{} must be a JSON object",
                    index + 1
                ));
            };
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if name.is_empty() {
                return Err(format!(
                    "Function declaration #{} must have a non-empty string \"name\"",
                    index + 1
                ));
            }
            if !names.insert(name.to_owned()) {
                return Err(format!(
                    "Function Declarations JSON contains duplicate function name \"{name}\""
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_contain_valid_declarations_for_all_tools() {
        let config = Config::default();
        assert!(config.confirm_destructive);
        assert!(config.notify_on_complete);
        assert!(config.auto_inject_setup);
        config
            .validate()
            .expect("default declarations must validate");

        let declarations: Value =
            serde_json::from_str(&config.function_declarations_json).expect("valid JSON");
        let names: Vec<&str> = declarations
            .as_array()
            .expect("array")
            .iter()
            .map(|declaration| declaration["name"].as_str().expect("name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "list_dir",
                "read_file",
                "write_file",
                "search_code",
                "run_command",
                "edit_file",
                "git_diff",
                "get_outline",
                "manage_file"
            ]
        );
        for tool in names {
            assert!(
                config.system_instructions.contains(tool),
                "default system instructions should mention {tool}"
            );
        }
    }

    #[test]
    fn validation_rejects_invalid_and_malformed_declarations() {
        assert!(Config::validate_function_declarations_json("{not json").is_err());
        assert!(Config::validate_function_declarations_json("{}")
            .expect_err("object is not an array")
            .contains("array"));
        assert!(Config::validate_function_declarations_json("[1]")
            .expect_err("primitive declaration")
            .contains("object"));
        assert!(Config::validate_function_declarations_json("[{}]")
            .expect_err("missing name")
            .contains("name"));
        assert!(
            Config::validate_function_declarations_json(r#"[{"name":"a"},{"name":"a"}]"#)
                .expect_err("duplicate name")
                .contains("duplicate")
        );
        Config::validate_function_declarations_json(
            r#"[{"name":"a","description":"ok","parameters":{"type":"object"}}]"#,
        )
        .expect("valid declaration");
    }

    #[test]
    fn recent_workspaces_are_deduplicated_and_capped() {
        let mut config = Config::default();
        assert!(config.recent_workspaces.is_empty());
        for index in 0..15 {
            config.record_recent(&format!("/workspace/{index}"));
        }
        config.record_recent("/workspace/10");
        assert_eq!(config.recent_workspaces.len(), MAX_RECENT_WORKSPACES);
        assert_eq!(config.recent_workspaces[0], "/workspace/10");
        assert_eq!(
            config
                .recent_workspaces
                .iter()
                .filter(|workspace| workspace.as_str() == "/workspace/10")
                .count(),
            1
        );
        assert!(config.remove_recent("/workspace/10"));
        assert!(!config.remove_recent("/workspace/10"));

        config.recent_workspaces = vec![
            "a".into(),
            "".into(),
            "a".into(),
            "b".into(),
            "c".into(),
            "d".into(),
            "e".into(),
            "f".into(),
            "g".into(),
            "h".into(),
            "i".into(),
            "j".into(),
            "k".into(),
        ];
        config.normalize();
        assert_eq!(config.recent_workspaces.len(), MAX_RECENT_WORKSPACES);
        assert!(!config
            .recent_workspaces
            .iter()
            .any(|entry| entry.is_empty()));
    }

    #[test]
    fn config_round_trips_and_corrupt_files_fall_back_to_defaults() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("nested").join(CONFIG_FILE_NAME);
        let mut config = Config {
            confirm_destructive: false,
            notify_on_complete: false,
            auto_inject_setup: false,
            system_instructions: "custom instructions".into(),
            function_declarations_json:
                r#"[{"name":"custom","description":"d","parameters":{"type":"object"}}]"#.into(),
            ..Config::default()
        };
        for index in 0..12 {
            config.recent_workspaces.push(format!("/tmp/{index}"));
        }
        config.record_recent("/tmp/final");

        config.save(&path).expect("save config");
        let loaded = Config::load(&path);
        assert_eq!(loaded, config);

        fs::write(&path, "{ definitely not json").expect("write corrupt config");
        assert_eq!(Config::load(&path), Config::default());

        fs::remove_file(&path).expect("remove config");
        assert_eq!(Config::load(&path), Config::default());
    }
}
