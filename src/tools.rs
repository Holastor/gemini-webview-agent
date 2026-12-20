//! Local tool implementations exposed to Google AI Studio.
//!
//! Every filesystem operation is resolved against a canonical workspace root and
//! rejects absolute paths, `..` escapes, symlinks, and (on Windows) reserved or
//! ambiguous path components. Tool results are returned as JSON values so the
//! web bridge can place them directly into AI Studio's function-response fields.

use std::{
    fmt,
    fs::{self, File},
    future::Future,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    pin::Pin,
    process::{Command as StdCommand, Output as StdOutput, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use ignore::WalkBuilder;
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use similar::TextDiff;
use tokio::{io::AsyncReadExt, process::Command, task::JoinHandle, time::timeout};

/// Maximum number of bytes returned by `read_file` when no line range is given.
const MAX_INLINE_READ_BYTES: usize = 100 * 1024;
/// Maximum number of results returned by a single `search_code` call.
const MAX_SEARCH_MATCHES: usize = 50;
/// How long `run_command` may run before it is terminated.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Only the last 15 KiB of each command output stream is returned.
const MAX_COMMAND_OUTPUT_BYTES: usize = 15 * 1024;
/// Git tool output (status/diff/revert) keeps only the last 20 KiB per stream.
const MAX_GIT_OUTPUT_BYTES: usize = 20 * 1024;
/// Large/binary-ish files are not worth scanning line by line for code search.
const MAX_SEARCH_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Matching lines are clipped to this many characters in search results.
const MAX_SEARCH_LINE_CHARS: usize = 500;
/// Upper bound for one directory listing.
const MAX_LIST_ENTRIES: usize = 1000;
/// Maximum number of declarations returned by `get_outline`.
const MAX_OUTLINE_ENTRIES: usize = 200;
/// Signatures longer than this are clipped in `get_outline`.
const MAX_OUTLINE_SIGNATURE_CHARS: usize = 240;
/// Heavy/generated directories hidden from `list_dir` and code search.
const EXCLUDED_DIR_NAMES: [&str; 4] = [".git", "target", "build", "node_modules"];
/// New-file confirmations show at most this many added lines before truncating.
const MAX_NEW_FILE_PREVIEW_LINES: usize = 30;
/// Existing-file diff previews are compacted to this many lines...
const MAX_DIFF_PREVIEW_LINES: usize = 160;
/// ...and this many bytes.
const MAX_DIFF_PREVIEW_BYTES: usize = 12 * 1024;
/// A single preview line longer than this is clipped.
const MAX_DIFF_PREVIEW_LINE_CHARS: usize = 500;

#[derive(Debug)]
enum ToolError {
    Message(String),
    Io {
        action: &'static str,
        path: String,
        source: io::Error,
    },
}

impl fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => formatter.write_str(message),
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "failed to {action} '{path}': {source}"),
        }
    }
}

impl std::error::Error for ToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Message(_) => None,
            Self::Io { source, .. } => Some(source),
        }
    }
}

fn error(message: impl Into<String>) -> ToolError {
    ToolError::Message(message.into())
}

fn parse_args<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments).map_err(|cause| error(format!("invalid arguments: {cause}")))
}

#[derive(Debug, Deserialize)]
struct ListDirArgs {
    #[serde(default)]
    path: String,
}

#[derive(Debug, Deserialize)]
struct ReadFileArgs {
    file_path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct WriteFileArgs {
    file_path: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct SearchCodeArgs {
    query: String,
    #[serde(default)]
    subpath: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunCommandArgs {
    command: String,
}

#[derive(Debug, Deserialize)]
struct EditFileArgs {
    file_path: String,
    old_text: String,
    new_text: String,
}

#[derive(Debug, Deserialize)]
struct GitDiffArgs {
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    revert: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GetOutlineArgs {
    file_path: String,
}

#[derive(Debug, Deserialize)]
struct ManageFileArgs {
    action: String,
    source_path: String,
    #[serde(default)]
    dest_path: Option<String>,
}

/// Structured confirmation query shown by the AI Studio UI before a
/// destructive tool call runs.
#[derive(Debug, Clone, Serialize)]
pub struct ConfirmationRequest {
    pub tool_name: String,
    pub action_badge: String,
    pub summary: String,
    pub details: String,
    pub diff_preview: Option<String>,
}

impl ConfirmationRequest {
    fn new(
        tool_name: &str,
        action_badge: &str,
        summary: impl Into<String>,
        details: impl Into<String>,
        diff_preview: Option<String>,
    ) -> Self {
        Self {
            tool_name: tool_name.to_owned(),
            action_badge: action_badge.to_owned(),
            summary: summary.into(),
            details: details.into(),
            diff_preview,
        }
    }
}

/// Async callback used to ask the UI (and ultimately the user) to confirm a
/// destructive tool call. It resolves to true only on explicit approval.
pub type ConfirmFuture = Pin<Box<dyn Future<Output = bool> + Send + 'static>>;
pub type ConfirmHandler = Arc<dyn Fn(ConfirmationRequest) -> ConfirmFuture + Send + Sync + 'static>;

/// A cheap-to-clone handle to the local workspace tools.
#[derive(Clone)]
pub struct Tools {
    root: Arc<PathBuf>,
    confirm: Option<ConfirmHandler>,
}

impl Tools {
    /// Creates a tool executor for an already canonicalized workspace root.
    pub fn new(canonical_root: PathBuf) -> Self {
        Self {
            root: Arc::new(canonical_root),
            confirm: None,
        }
    }

    /// Creates a tool executor that asks for confirmation before destructive
    /// calls (`write_file`, `edit_file`, `manage_file`, `git_diff(revert=true)`
    /// and `run_command`).
    pub fn with_confirmation(canonical_root: PathBuf, confirm: ConfirmHandler) -> Self {
        Self {
            root: Arc::new(canonical_root),
            confirm: Some(confirm),
        }
    }

    /// Canonical workspace root shared by every tool invocation.
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// Executes a single function call. This method never panics for bad model
    /// input; failures are represented as `{"ok": false, "error": "..."}`.
    pub async fn execute(&self, name: &str, arguments: Value) -> Value {
        if name == "run_command" {
            return self.run_command(arguments).await;
        }
        if !matches!(
            name,
            "list_dir"
                | "read_file"
                | "write_file"
                | "search_code"
                | "edit_file"
                | "git_diff"
                | "get_outline"
                | "manage_file"
        ) {
            return error_result(format!("unknown tool '{name}'"));
        }

        match self.confirmation_request(name, &arguments) {
            Ok(Some(request)) => {
                if let Err(cause) = self.confirm_action(request).await {
                    eprintln!("[tool] {name} denied by the user");
                    return error_result(cause.to_string());
                }
            }
            Ok(None) => {}
            Err(cause) => {
                eprintln!("[tool] {name} failed: {cause}");
                return error_result(cause.to_string());
            }
        }

        let tools = self.clone();
        let tool_name = name.to_owned();
        match tokio::task::spawn_blocking(move || tools.execute_blocking(&tool_name, arguments))
            .await
        {
            Ok(result) => result,
            Err(cause) => error_result(format!("tool '{name}' task failed: {cause}")),
        }
    }

    fn execute_blocking(&self, name: &str, arguments: Value) -> Value {
        let result = match name {
            "list_dir" => {
                parse_args::<ListDirArgs>(arguments).and_then(|args| self.list_dir(&args))
            }
            "read_file" => {
                parse_args::<ReadFileArgs>(arguments).and_then(|args| self.read_file(&args))
            }
            "write_file" => {
                parse_args::<WriteFileArgs>(arguments).and_then(|args| self.write_file(&args))
            }
            "search_code" => {
                parse_args::<SearchCodeArgs>(arguments).and_then(|args| self.search_code(&args))
            }
            "edit_file" => {
                parse_args::<EditFileArgs>(arguments).and_then(|args| self.edit_file(&args))
            }
            "git_diff" => {
                parse_args::<GitDiffArgs>(arguments).and_then(|args| self.git_diff(&args))
            }
            "get_outline" => {
                parse_args::<GetOutlineArgs>(arguments).and_then(|args| self.get_outline(&args))
            }
            "manage_file" => {
                parse_args::<ManageFileArgs>(arguments).and_then(|args| self.manage_file(&args))
            }
            other => Err(error(format!("unknown tool '{other}'"))),
        };

        match result {
            Ok(data) => success_result(data),
            Err(cause) => {
                eprintln!("[tool] {name} failed: {cause}");
                error_result(cause.to_string())
            }
        }
    }

    /// Builds the structured confirmation query for tools that change files or
    /// execute code. The AI Studio bridge renders it as an inline card.
    fn confirmation_request(
        &self,
        name: &str,
        arguments: &Value,
    ) -> Result<Option<ConfirmationRequest>, ToolError> {
        if self.confirm.is_none() {
            return Ok(None);
        }

        let request = match name {
            "write_file" => {
                let args: WriteFileArgs = parse_args(arguments.clone())?;
                let target = self.resolve_for_write(&args.file_path)?;
                let relative = self.relative_display(&target);
                let existed = target.is_file();
                let mut details = if existed {
                    format!(
                        "Overwrite '{}' with {} new byte(s).",
                        relative,
                        args.content.len()
                    )
                } else {
                    format!("Create '{}' with {} byte(s).", relative, args.content.len())
                };
                let diff_preview = if existed {
                    match fs::read_to_string(&target) {
                        Ok(old_content) => {
                            let preview = build_unified_diff_preview(&old_content, &args.content);
                            (!preview.is_empty()).then_some(preview)
                        }
                        Err(_cause) => {
                            details.push_str(
                                " The existing file is binary or not valid UTF-8; no text diff is available.",
                            );
                            None
                        }
                    }
                } else {
                    Some(build_new_file_preview(&args.content))
                };
                Some(ConfirmationRequest::new(
                    "write_file",
                    "WRITE",
                    relative,
                    details,
                    diff_preview,
                ))
            }
            "edit_file" => {
                let args: EditFileArgs = parse_args(arguments.clone())?;
                if args.old_text.is_empty() {
                    return Err(error("old_text must not be empty"));
                }
                let file_path = self.resolve_existing(&args.file_path)?;
                let metadata = fs::metadata(&file_path)
                    .map_err(|cause| self.io_error("inspect", &file_path, cause))?;
                if !metadata.is_file() {
                    return Err(error(format!(
                        "'{}' is not a regular file",
                        self.relative_display(&file_path)
                    )));
                }
                let relative = self.relative_display(&file_path);
                let content = fs::read_to_string(&file_path).map_err(|cause| {
                    if cause.kind() == io::ErrorKind::InvalidData {
                        error(format!("'{relative}' is not valid UTF-8 text"))
                    } else {
                        self.io_error("read", &file_path, cause)
                    }
                })?;
                if content.contains('\0') {
                    return Err(error(format!(
                        "'{relative}' appears to be a binary file (contains NUL bytes)"
                    )));
                }
                let occurrences = content.matches(&args.old_text).count();
                if occurrences == 0 {
                    return Err(error("old_text not found in file"));
                }
                if occurrences > 1 {
                    return Err(error(
                        "old_text matched multiple times; include more surrounding context lines to make it unique",
                    ));
                }
                let updated = content.replacen(&args.old_text, &args.new_text, 1);
                let preview = build_unified_diff_preview(&content, &updated);
                let details = format!(
                    "Replace one occurrence in '{}' ({} character(s) -> {} character(s)).",
                    relative,
                    args.old_text.chars().count(),
                    args.new_text.chars().count()
                );
                Some(ConfirmationRequest::new(
                    "edit_file",
                    "EDIT",
                    relative,
                    details,
                    (!preview.is_empty()).then_some(preview),
                ))
            }
            "manage_file" => {
                let args: ManageFileArgs = parse_args(arguments.clone())?;
                match args.action.as_str() {
                    "delete" => Some(ConfirmationRequest::new(
                        "manage_file",
                        "DELETE",
                        args.source_path,
                        "Permanently delete this file or empty directory.",
                        None,
                    )),
                    "move" => {
                        let destination = args
                            .dest_path
                            .as_deref()
                            .ok_or_else(|| error("dest_path is required for action 'move'"))?;
                        Some(ConfirmationRequest::new(
                            "manage_file",
                            "MOVE",
                            format!("{} -> {}", args.source_path, destination),
                            "Move this item within the project workspace.",
                            None,
                        ))
                    }
                    other => {
                        return Err(error(format!(
                            "unsupported action '{other}'; expected 'delete' or 'move'"
                        )));
                    }
                }
            }
            "git_diff" => {
                let args: GitDiffArgs = parse_args(arguments.clone())?;
                if args.revert == Some(true) {
                    let file_path = args
                        .file_path
                        .as_deref()
                        .ok_or_else(|| error("file_path is required when revert is true"))?;
                    Some(ConfirmationRequest::new(
                        "git_diff",
                        "REVERT",
                        file_path,
                        "Discard all uncommitted changes with 'git checkout --'.",
                        None,
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };
        Ok(request)
    }

    async fn confirm_action(&self, request: ConfirmationRequest) -> Result<(), ToolError> {
        let Some(confirm) = &self.confirm else {
            return Ok(());
        };
        if confirm(request).await {
            Ok(())
        } else {
            Err(error("Action denied by the user"))
        }
    }

    // ---------------------------------------------------------------------
    // Path confinement
    // ---------------------------------------------------------------------

    /// Lexically normalizes a workspace-relative path. Parent components are
    /// allowed only while they stay inside the root; any attempt to pop above
    /// the root, and every absolute/prefix path, is rejected.
    fn normalize_relative(raw: &str) -> Result<PathBuf, ToolError> {
        if raw.contains('\0') {
            return Err(error("path contains a NUL byte"));
        }

        let mut normalized = PathBuf::new();
        for component in Path::new(raw).components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    return Err(error(
                        "path must be relative to the project workspace; absolute paths are not allowed",
                    ));
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(error("path escapes the project workspace"));
                    }
                }
                Component::Normal(part) => {
                    validate_platform_component(part)?;
                    normalized.push(part);
                }
            }
        }
        Ok(normalized)
    }

    /// Resolves an existing path and verifies every component stays inside the
    /// workspace. Symlinks are always rejected, including links that point back
    /// into the workspace, so the checked path is the path that gets opened.
    fn resolve_existing(&self, raw: &str) -> Result<PathBuf, ToolError> {
        let relative = Self::normalize_relative(raw)?;
        let root = self.root.as_path();
        let mut current = root.to_path_buf();
        let mut canonical = root.to_path_buf();

        for component in relative.components() {
            current.push(component.as_os_str());
            let metadata = fs::symlink_metadata(&current)
                .map_err(|cause| self.io_error("access", &current, cause))?;
            if metadata.file_type().is_symlink() {
                return Err(error(format!(
                    "refusing to follow symlink '{}'",
                    self.relative_display(&current)
                )));
            }

            // Checking containment after every component also stops directory
            // junctions/reparse points that would leave the workspace.
            canonical = fs::canonicalize(&current)
                .map_err(|cause| self.io_error("resolve", &current, cause))?;
            if !canonical.starts_with(root) {
                return Err(error(format!(
                    "path '{}' escapes the project workspace",
                    self.relative_display(&current)
                )));
            }
        }

        Ok(canonical)
    }

    /// Resolves a path that may not exist yet (for `write_file`). The deepest
    /// existing ancestor must be inside the workspace and contain no symlinks;
    /// missing components are then appended to that canonical ancestor.
    fn resolve_for_write(&self, raw: &str) -> Result<PathBuf, ToolError> {
        let relative = Self::normalize_relative(raw)?;
        if relative.as_os_str().is_empty() {
            return Err(error("file_path must name a file"));
        }

        let root = self.root.as_path();
        let components: Vec<Component<'_>> = relative.components().collect();
        let mut current = root.to_path_buf();

        for (index, component) in components.iter().enumerate() {
            current.push(component.as_os_str());
            let is_last = index + 1 == components.len();

            match fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(error(format!(
                            "refusing to follow symlink '{}'",
                            self.relative_display(&current)
                        )));
                    }
                    if is_last {
                        if !metadata.is_file() {
                            return Err(error(format!(
                                "target '{}' exists and is not a regular file",
                                self.relative_display(&current)
                            )));
                        }
                    } else if !metadata.is_dir() {
                        return Err(error(format!(
                            "'{}' is not a directory",
                            self.relative_display(&current)
                        )));
                    }

                    let canonical = fs::canonicalize(&current)
                        .map_err(|cause| self.io_error("resolve", &current, cause))?;
                    if !canonical.starts_with(root) {
                        return Err(error(format!(
                            "path '{}' escapes the project workspace",
                            self.relative_display(&current)
                        )));
                    }
                }
                Err(cause) if cause.kind() == io::ErrorKind::NotFound => {
                    let parent = current
                        .parent()
                        .ok_or_else(|| error("write target has no parent directory"))?;
                    let canonical_parent = fs::canonicalize(parent)
                        .map_err(|error| self.io_error("resolve parent of", parent, error))?;
                    if !canonical_parent.starts_with(root) {
                        return Err(error(format!(
                            "path '{}' escapes the project workspace",
                            self.relative_display(&current)
                        )));
                    }

                    let mut target = canonical_parent;
                    for missing in &components[index..] {
                        target.push(missing.as_os_str());
                    }
                    return Ok(target);
                }
                Err(cause) => return Err(self.io_error("inspect", &current, cause)),
            }
        }

        let canonical = fs::canonicalize(&current)
            .map_err(|cause| self.io_error("resolve", &current, cause))?;
        if !canonical.starts_with(root) {
            return Err(error(format!(
                "path '{}' escapes the project workspace",
                self.relative_display(&current)
            )));
        }
        Ok(canonical)
    }

    /// Resolves a destination path that must not exist yet. Existing ancestor
    /// directories are canonicalized and checked against the workspace root;
    /// missing trailing components are appended verbatim. Missing directories
    /// are not created here.
    fn resolve_new_path(&self, raw: &str, label: &str) -> Result<PathBuf, ToolError> {
        let relative = Self::normalize_relative(raw)?;
        if relative.as_os_str().is_empty() {
            return Err(error(format!("{label} must not be the workspace root")));
        }

        let root = self.root.as_path();
        let components: Vec<Component<'_>> = relative.components().collect();
        let mut current = root.to_path_buf();

        for (index, component) in components.iter().enumerate() {
            current.push(component.as_os_str());
            let is_last = index + 1 == components.len();

            match fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(error(format!(
                            "refusing to follow symlink '{}'",
                            self.relative_display(&current)
                        )));
                    }
                    if is_last {
                        return Err(error(format!(
                            "destination '{}' already exists",
                            self.relative_display(&current)
                        )));
                    }
                    if !metadata.is_dir() {
                        return Err(error(format!(
                            "'{}' is not a directory",
                            self.relative_display(&current)
                        )));
                    }

                    let canonical = fs::canonicalize(&current)
                        .map_err(|cause| self.io_error("resolve", &current, cause))?;
                    if !canonical.starts_with(root) {
                        return Err(error(format!(
                            "path '{}' escapes the project workspace",
                            self.relative_display(&current)
                        )));
                    }
                }
                Err(cause) if cause.kind() == io::ErrorKind::NotFound => {
                    let parent = current
                        .parent()
                        .ok_or_else(|| error("destination has no parent directory"))?;
                    let canonical_parent = fs::canonicalize(parent)
                        .map_err(|cause| self.io_error("resolve parent of", parent, cause))?;
                    if !canonical_parent.starts_with(root) {
                        return Err(error(format!(
                            "path '{}' escapes the project workspace",
                            self.relative_display(&current)
                        )));
                    }

                    let mut target = canonical_parent;
                    for missing in &components[index..] {
                        target.push(missing.as_os_str());
                    }
                    return Ok(target);
                }
                Err(cause) => return Err(self.io_error("inspect", &current, cause)),
            }
        }

        Err(error(format!(
            "destination '{}' already exists",
            self.relative_display(&current)
        )))
    }

    fn relative_display(&self, path: &Path) -> String {
        let relative = path.strip_prefix(self.root.as_path()).unwrap_or(path);
        let parts: Vec<String> = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        if parts.is_empty() {
            ".".to_owned()
        } else {
            parts.join("/")
        }
    }

    fn io_error(&self, action: &'static str, path: &Path, source: io::Error) -> ToolError {
        ToolError::Io {
            action,
            path: self.relative_display(path),
            source,
        }
    }

    // ---------------------------------------------------------------------
    // list_dir
    // ---------------------------------------------------------------------

    fn list_dir(&self, args: &ListDirArgs) -> Result<Value, ToolError> {
        let directory = self.resolve_existing(&args.path)?;
        let metadata = fs::metadata(&directory)
            .map_err(|cause| self.io_error("inspect", &directory, cause))?;
        if !metadata.is_dir() {
            return Err(error(format!(
                "'{}' is not a directory",
                self.relative_display(&directory)
            )));
        }

        let read_dir = fs::read_dir(&directory)
            .map_err(|cause| self.io_error("read directory", &directory, cause))?;
        let mut entries: Vec<DirEntryInfo> = Vec::new();
        for item in read_dir {
            let entry = item.map_err(|cause| self.io_error("read directory", &directory, cause))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_excluded_dir(&name) {
                continue;
            }

            let fallback_path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|cause| self.io_error("inspect", &fallback_path, cause))?;
            let (kind, rank, size) = if file_type.is_dir() {
                ("directory", 0_u8, None)
            } else if file_type.is_file() {
                let size = entry.metadata().ok().map(|meta| meta.len());
                ("file", 1_u8, size)
            } else if file_type.is_symlink() {
                ("symlink", 2_u8, None)
            } else {
                ("other", 3_u8, None)
            };

            entries.push(DirEntryInfo {
                name,
                kind,
                rank,
                size,
            });
        }

        entries.sort_by(|left, right| {
            left.rank
                .cmp(&right.rank)
                .then_with(|| {
                    left.name
                        .to_ascii_lowercase()
                        .cmp(&right.name.to_ascii_lowercase())
                })
                .then_with(|| left.name.cmp(&right.name))
        });

        let total_entries = entries.len();
        entries.truncate(MAX_LIST_ENTRIES);
        let serialized: Vec<Value> = entries
            .into_iter()
            .map(|entry| {
                let mut value = json!({
                    "name": entry.name,
                    "type": entry.kind,
                });
                if let Some(size) = entry.size {
                    value["size"] = Value::from(size);
                }
                value
            })
            .collect();

        Ok(json!({
            "path": self.relative_display(&directory),
            "entries": serialized,
            "truncated": total_entries > MAX_LIST_ENTRIES,
            "limit": MAX_LIST_ENTRIES,
        }))
    }

    // ---------------------------------------------------------------------
    // read_file
    // ---------------------------------------------------------------------

    fn read_file(&self, args: &ReadFileArgs) -> Result<Value, ToolError> {
        let file_path = self.resolve_existing(&args.file_path)?;
        let metadata = fs::metadata(&file_path)
            .map_err(|cause| self.io_error("inspect", &file_path, cause))?;
        if !metadata.is_file() {
            return Err(error(format!(
                "'{}' is not a regular file",
                self.relative_display(&file_path)
            )));
        }
        let relative = self.relative_display(&file_path);

        if args.start_line.is_none() && args.end_line.is_none() {
            return self.read_file_whole(&file_path, &relative, metadata.len());
        }

        self.read_file_range(
            &file_path,
            &relative,
            metadata.len(),
            args.start_line,
            args.end_line,
        )
    }

    fn read_file_whole(
        &self,
        file_path: &Path,
        relative: &str,
        metadata_size: u64,
    ) -> Result<Value, ToolError> {
        let mut file =
            File::open(file_path).map_err(|cause| self.io_error("open", file_path, cause))?;
        // Read one byte past the inline limit so files that grew after the
        // metadata check are still truncated correctly.
        let mut bytes = Vec::with_capacity(MAX_INLINE_READ_BYTES + 1);
        Read::by_ref(&mut file)
            .take((MAX_INLINE_READ_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|cause| self.io_error("read", file_path, cause))?;

        if bytes.len() > MAX_INLINE_READ_BYTES {
            let prefix = &bytes[..MAX_INLINE_READ_BYTES];
            let mut content = decode_text_prefix(prefix, relative)?;
            if let Some(last_newline) = content.rfind('\n') {
                // Only trim to a complete line when that does not throw away
                // most of the budget (e.g. a minified single-line file).
                if last_newline + 1 >= MAX_INLINE_READ_BYTES / 2 {
                    content.truncate(last_newline + 1);
                }
            }
            let size_bytes = metadata_size.max(bytes.len() as u64);
            let warning = format!(
                "File '{relative}' is {size_bytes} bytes, which exceeds the {MAX_INLINE_READ_BYTES}-byte inline read limit. Only the first {} bytes were returned. Call read_file with start_line and end_line to read a specific range.",
                content.len()
            );
            return Ok(json!({
                "file_path": relative,
                "content": content,
                "truncated": true,
                "size_bytes": size_bytes,
                "returned_bytes": content.len(),
                "limit_bytes": MAX_INLINE_READ_BYTES,
                "warning": warning,
            }));
        }

        if bytes.contains(&0) {
            return Err(error(format!(
                "'{relative}' appears to be a binary file (contains NUL bytes)"
            )));
        }
        let line_count = bytes.iter().filter(|byte| **byte == b'\n').count();
        let content = String::from_utf8(bytes)
            .map_err(|_| error(format!("'{relative}' is not valid UTF-8 text")))?;
        let line_count = if content.is_empty() {
            0
        } else if content.ends_with('\n') {
            line_count
        } else {
            line_count + 1
        };

        Ok(json!({
            "file_path": relative,
            "content": content,
            "truncated": false,
            "size_bytes": metadata_size,
            "line_count": line_count,
        }))
    }

    fn read_file_range(
        &self,
        file_path: &Path,
        relative: &str,
        size_bytes: u64,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<Value, ToolError> {
        let start = start_line.unwrap_or(1);
        if start == 0 {
            return Err(error("start_line is 1-based and must be at least 1"));
        }
        if let Some(end) = end_line {
            if end == 0 {
                return Err(error("end_line is 1-based and must be at least 1"));
            }
            if end < start {
                return Err(error(format!(
                    "end_line ({end}) must be greater than or equal to start_line ({start})"
                )));
            }
        }

        let file =
            File::open(file_path).map_err(|cause| self.io_error("open", file_path, cause))?;
        let mut reader = BufReader::new(file);
        let mut buffer = String::new();
        let mut content = String::new();
        let mut line_number = 0_usize;
        let mut lines_returned = 0_usize;

        loop {
            buffer.clear();
            let bytes_read = reader.read_line(&mut buffer).map_err(|cause| {
                if cause.kind() == io::ErrorKind::InvalidData {
                    error(format!("'{relative}' is not valid UTF-8 text"))
                } else {
                    self.io_error("read", file_path, cause)
                }
            })?;
            if bytes_read == 0 {
                break;
            }
            if buffer.contains('\0') {
                return Err(error(format!(
                    "'{relative}' appears to be a binary file (contains NUL bytes)"
                )));
            }

            line_number += 1;
            if line_number < start {
                continue;
            }
            if let Some(end) = end_line {
                if line_number > end {
                    break;
                }
            }

            if buffer.ends_with('\n') {
                buffer.pop();
                if buffer.ends_with('\r') {
                    buffer.pop();
                }
            }
            if lines_returned > 0 {
                content.push('\n');
            }
            content.push_str(&buffer);
            lines_returned += 1;

            if let Some(end) = end_line {
                if line_number >= end {
                    break;
                }
            }
        }

        Ok(json!({
            "file_path": relative,
            "content": content,
            "start_line": start,
            "end_line": end_line,
            "lines_returned": lines_returned,
            "truncated": false,
            "size_bytes": size_bytes,
        }))
    }

    // ---------------------------------------------------------------------
    // write_file
    // ---------------------------------------------------------------------

    fn write_file(&self, args: &WriteFileArgs) -> Result<Value, ToolError> {
        let target = self.resolve_for_write(&args.file_path)?;
        let relative = self.relative_display(&target);
        let existed = target.is_file();

        // Log the write before touching the filesystem, as required for an
        // auditable local agent. Contents are never written to the console.
        log_line(format!(
            "write_file -> '{relative}' ({} bytes, {})",
            args.content.len(),
            if existed { "overwrite" } else { "create" }
        ));

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|cause| self.io_error("create parent directory for", &target, cause))?;
        }
        fs::write(&target, args.content.as_bytes())
            .map_err(|cause| self.io_error("write", &target, cause))?;

        Ok(json!({
            "file_path": relative,
            "bytes_written": args.content.len(),
            "overwritten": existed,
        }))
    }

    // ---------------------------------------------------------------------
    // edit_file
    // ---------------------------------------------------------------------

    fn edit_file(&self, args: &EditFileArgs) -> Result<Value, ToolError> {
        if args.old_text.is_empty() {
            return Err(error("old_text must not be empty"));
        }

        let file_path = self.resolve_existing(&args.file_path)?;
        let metadata = fs::metadata(&file_path)
            .map_err(|cause| self.io_error("inspect", &file_path, cause))?;
        if !metadata.is_file() {
            return Err(error(format!(
                "'{}' is not a regular file",
                self.relative_display(&file_path)
            )));
        }
        let relative = self.relative_display(&file_path);

        let content = fs::read_to_string(&file_path).map_err(|cause| {
            if cause.kind() == io::ErrorKind::InvalidData {
                error(format!("'{relative}' is not valid UTF-8 text"))
            } else {
                self.io_error("read", &file_path, cause)
            }
        })?;
        if content.contains('\0') {
            return Err(error(format!(
                "'{relative}' appears to be a binary file (contains NUL bytes)"
            )));
        }

        let occurrences = content.matches(&args.old_text).count();
        if occurrences == 0 {
            return Err(error("old_text not found in file"));
        }
        if occurrences > 1 {
            return Err(error(
                "old_text matched multiple times; include more surrounding context lines to make it unique",
            ));
        }

        let updated = content.replacen(&args.old_text, &args.new_text, 1);
        log_line(format!(
            "edit_file -> '{relative}' (replace {} byte(s) with {} byte(s))",
            args.old_text.len(),
            args.new_text.len()
        ));
        fs::write(&file_path, updated.as_bytes())
            .map_err(|cause| self.io_error("write", &file_path, cause))?;

        Ok(json!({
            "file_path": relative,
            "replacements": 1,
            "bytes_written": updated.len(),
        }))
    }

    // ---------------------------------------------------------------------
    // manage_file
    // ---------------------------------------------------------------------

    fn manage_file(&self, args: &ManageFileArgs) -> Result<Value, ToolError> {
        match args.action.as_str() {
            "delete" => {
                let normalized = Self::normalize_relative(&args.source_path)?;
                if normalized.as_os_str().is_empty() {
                    return Err(error("cannot delete the workspace root"));
                }

                let source = self.resolve_existing(&args.source_path)?;
                let relative = self.relative_display(&source);
                let metadata = fs::metadata(&source)
                    .map_err(|cause| self.io_error("inspect", &source, cause))?;

                if metadata.is_file() {
                    log_line(format!("manage_file delete -> '{relative}' (file)"));
                    fs::remove_file(&source)
                        .map_err(|cause| self.io_error("delete", &source, cause))?;
                    Ok(json!({
                        "action": "delete",
                        "path": relative,
                        "kind": "file",
                    }))
                } else if metadata.is_dir() {
                    let mut entries = fs::read_dir(&source)
                        .map_err(|cause| self.io_error("read directory", &source, cause))?;
                    match entries.next() {
                        Some(Ok(_)) => {
                            return Err(error(format!(
                                "directory '{relative}' is not empty; only files and empty directories can be deleted"
                            )));
                        }
                        Some(Err(cause)) => {
                            return Err(self.io_error("read directory", &source, cause));
                        }
                        None => {}
                    }
                    log_line(format!(
                        "manage_file delete -> '{relative}' (empty directory)"
                    ));
                    fs::remove_dir(&source)
                        .map_err(|cause| self.io_error("delete", &source, cause))?;
                    Ok(json!({
                        "action": "delete",
                        "path": relative,
                        "kind": "directory",
                    }))
                } else {
                    Err(error(format!(
                        "'{relative}' is neither a regular file nor a directory"
                    )))
                }
            }
            "move" => {
                let normalized_source = Self::normalize_relative(&args.source_path)?;
                if normalized_source.as_os_str().is_empty() {
                    return Err(error("cannot move the workspace root"));
                }
                let destination_raw = args
                    .dest_path
                    .as_deref()
                    .ok_or_else(|| error("dest_path is required for action 'move'"))?;
                let normalized_destination = Self::normalize_relative(destination_raw)?;
                if normalized_destination.as_os_str().is_empty() {
                    return Err(error("dest_path must not be the workspace root"));
                }

                let source = self.resolve_existing(&args.source_path)?;
                let source_relative = self.relative_display(&source);
                let source_metadata = fs::metadata(&source)
                    .map_err(|cause| self.io_error("inspect", &source, cause))?;
                let destination = self.resolve_new_path(destination_raw, "dest_path")?;

                if source_metadata.is_dir() {
                    let mut ancestor = destination.parent();
                    while let Some(candidate) = ancestor {
                        if let Ok(canonical) = fs::canonicalize(candidate) {
                            if canonical.starts_with(&source) {
                                return Err(error(
                                    "cannot move a directory into one of its own subdirectories",
                                ));
                            }
                            break;
                        }
                        ancestor = candidate.parent();
                    }
                }

                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).map_err(|cause| {
                        self.io_error("create parent directory for", &destination, cause)
                    })?;
                }
                let destination_relative = self.relative_display(&destination);
                log_line(format!(
                    "manage_file move -> '{source_relative}' -> '{destination_relative}'"
                ));
                fs::rename(&source, &destination)
                    .map_err(|cause| self.io_error("move", &source, cause))?;

                Ok(json!({
                    "action": "move",
                    "source": source_relative,
                    "destination": destination_relative,
                }))
            }
            other => Err(error(format!(
                "unsupported action '{other}'; expected 'delete' or 'move'"
            ))),
        }
    }

    // ---------------------------------------------------------------------
    // get_outline
    // ---------------------------------------------------------------------

    fn get_outline(&self, args: &GetOutlineArgs) -> Result<Value, ToolError> {
        let file_path = self.resolve_existing(&args.file_path)?;
        let metadata = fs::metadata(&file_path)
            .map_err(|cause| self.io_error("inspect", &file_path, cause))?;
        if !metadata.is_file() {
            return Err(error(format!(
                "'{}' is not a regular file",
                self.relative_display(&file_path)
            )));
        }
        let relative = self.relative_display(&file_path);
        let patterns = outline_patterns();
        let file =
            File::open(&file_path).map_err(|cause| self.io_error("open", &file_path, cause))?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut line_number = 0_usize;
        let mut outline: Vec<Value> = Vec::new();
        let mut truncated = false;

        loop {
            line.clear();
            let bytes_read = reader.read_line(&mut line).map_err(|cause| {
                if cause.kind() == io::ErrorKind::InvalidData {
                    error(format!("'{relative}' is not valid UTF-8 text"))
                } else {
                    self.io_error("read", &file_path, cause)
                }
            })?;
            if bytes_read == 0 {
                break;
            }
            if line.contains('\0') {
                return Err(error(format!(
                    "'{relative}' appears to be a binary file (contains NUL bytes)"
                )));
            }
            line_number += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() || is_outline_comment_line(trimmed) {
                continue;
            }
            let Some(signature) = outline_signature(trimmed, patterns) else {
                continue;
            };
            if outline.len() >= MAX_OUTLINE_ENTRIES {
                truncated = true;
                break;
            }
            outline.push(json!({
                "line": line_number,
                "signature": signature,
            }));
        }

        Ok(json!({
            "file_path": relative,
            "outline": outline,
            "count": outline.len(),
            "truncated": truncated,
            "limit": MAX_OUTLINE_ENTRIES,
        }))
    }

    // ---------------------------------------------------------------------
    // git_diff
    // ---------------------------------------------------------------------

    fn git_diff(&self, args: &GitDiffArgs) -> Result<Value, ToolError> {
        if args.revert == Some(true) {
            let raw = args
                .file_path
                .as_deref()
                .ok_or_else(|| error("file_path is required when revert is true"))?;
            let normalized = Self::normalize_relative(raw)?;
            if normalized.as_os_str().is_empty() {
                return Err(error("file_path must name a file"));
            }
            // `resolve_for_write` validates parents/symlinks and also works for a
            // file that was deleted from the worktree but still exists in HEAD.
            let target = self.resolve_for_write(raw)?;
            let git_path = self.relative_display(&target);
            log_line(format!("git_diff revert -> '{git_path}'"));
            let output = self.run_git(&["checkout", "--", &git_path])?;
            if !output.status.success() {
                return Err(git_failure("checkout", &output));
            }
            let (stdout, stdout_truncated) = tail_text(&output.stdout, MAX_GIT_OUTPUT_BYTES);
            let (stderr, stderr_truncated) = tail_text(&output.stderr, MAX_GIT_OUTPUT_BYTES);
            return Ok(json!({
                "reverted": git_path,
                "exit_code": output.status.code(),
                "stdout": stdout,
                "stderr": stderr,
                "stdout_truncated": stdout_truncated,
                "stderr_truncated": stderr_truncated,
            }));
        }

        let file_path = match args.file_path.as_deref() {
            Some(raw) => {
                if raw.is_empty() {
                    return Err(error("file_path must not be empty"));
                }
                let normalized = Self::normalize_relative(raw)?;
                if normalized.as_os_str().is_empty() {
                    return Err(error("file_path must not be empty"));
                }
                Some(slash_relative(&normalized))
            }
            None => None,
        };

        let status_output = self.run_git(&["status", "--short"])?;
        if !status_output.status.success() {
            return Err(git_failure("status", &status_output));
        }
        let diff_arguments: Vec<String> = match &file_path {
            Some(file_path) => vec!["diff".to_owned(), "--".to_owned(), file_path.clone()],
            None => vec!["diff".to_owned()],
        };
        let diff_refs: Vec<&str> = diff_arguments.iter().map(String::as_str).collect();
        let diff_output = self.run_git(&diff_refs)?;
        if !diff_output.status.success() {
            return Err(git_failure("diff", &diff_output));
        }

        let (status, status_truncated) = tail_text(&status_output.stdout, MAX_GIT_OUTPUT_BYTES);
        let (diff, diff_truncated) = tail_text(&diff_output.stdout, MAX_GIT_OUTPUT_BYTES);
        Ok(json!({
            "file_path": file_path,
            "status": status,
            "diff": diff,
            "status_truncated": status_truncated,
            "diff_truncated": diff_truncated,
            "output_limit_bytes": MAX_GIT_OUTPUT_BYTES,
        }))
    }

    fn run_git(&self, arguments: &[&str]) -> Result<StdOutput, ToolError> {
        StdCommand::new("git")
            .args(arguments)
            .current_dir(self.root.as_path())
            .env("GIT_PAGER", "cat")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .output()
            .map_err(|cause| error(format!("failed to run git: {cause}")))
    }

    // ---------------------------------------------------------------------
    // search_code
    // ---------------------------------------------------------------------

    fn search_code(&self, args: &SearchCodeArgs) -> Result<Value, ToolError> {
        if args.query.is_empty() {
            return Err(error("query must not be empty"));
        }
        let regex = Regex::new(&args.query)
            .map_err(|cause| error(format!("invalid regular expression in query: {cause}")))?;

        let search_root = match args.subpath.as_deref() {
            Some(subpath) if !subpath.is_empty() => self.resolve_existing(subpath)?,
            _ => self.root.as_path().to_path_buf(),
        };
        let metadata = fs::metadata(&search_root)
            .map_err(|cause| self.io_error("inspect", &search_root, cause))?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(error(format!(
                "'{}' is not a file or directory",
                self.relative_display(&search_root)
            )));
        }

        let mut matches: Vec<Value> = Vec::new();
        let mut limit_reached = false;

        if metadata.is_file() {
            if metadata.len() <= MAX_SEARCH_FILE_BYTES {
                let relative = self.relative_display(&search_root);
                let (found, more) =
                    scan_file_for_matches(&search_root, &relative, &regex, MAX_SEARCH_MATCHES)
                        .map_err(|cause| self.io_error("search", &search_root, cause))?;
                matches.extend(found);
                limit_reached = more;
            }
        } else {
            let mut builder = WalkBuilder::new(&search_root);
            builder.standard_filters(true);
            builder.follow_links(false);
            // Respect .gitignore files even when the directory is not itself a
            // Git repository (for example a freshly copied project).
            builder.require_git(false);
            builder.filter_entry(|entry| {
                if entry.depth() == 0 {
                    // The walk root is an explicitly requested subpath. Allow it
                    // even when its name is normally skipped during traversal.
                    return true;
                }
                if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                    return !is_excluded_dir(&entry.file_name().to_string_lossy());
                }
                true
            });

            for entry_result in builder.build() {
                let entry = match entry_result {
                    Ok(entry) => entry,
                    Err(cause) => {
                        eprintln!("[tool] search_code: skipping unreadable path: {cause}");
                        continue;
                    }
                };
                if entry.depth() == 0 {
                    continue;
                }
                let Some(file_type) = entry.file_type() else {
                    continue;
                };
                if !file_type.is_file() {
                    continue;
                }

                // Ignore does not follow symlinks by default, but canonicalizing
                // each candidate guarantees a junction cannot leak outside files.
                let canonical = match fs::canonicalize(entry.path()) {
                    Ok(path) => path,
                    Err(_) => continue,
                };
                if !canonical.starts_with(self.root.as_path()) {
                    continue;
                }
                let file_metadata = match fs::metadata(&canonical) {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if !file_metadata.is_file() || file_metadata.len() > MAX_SEARCH_FILE_BYTES {
                    continue;
                }

                let relative = self.relative_display(&canonical);
                let remaining = MAX_SEARCH_MATCHES - matches.len();
                let (found, more) =
                    match scan_file_for_matches(&canonical, &relative, &regex, remaining) {
                        Ok(result) => result,
                        Err(cause) => {
                            eprintln!("[tool] search_code: failed to read '{relative}': {cause}");
                            continue;
                        }
                    };
                matches.extend(found);
                // Only report the cap when a 51st match really exists. Once 50
                // matches were collected, remaining files are scanned with a
                // limit of zero until the first extra match proves truncation.
                if more {
                    limit_reached = true;
                    break;
                }
            }
        }

        Ok(json!({
            "query": args.query,
            "subpath": self.relative_display(&search_root),
            "matches": matches,
            "match_count": matches.len(),
            "limit": MAX_SEARCH_MATCHES,
            "limit_reached": limit_reached,
        }))
    }

    // ---------------------------------------------------------------------
    // run_command
    // ---------------------------------------------------------------------

    async fn run_command(&self, arguments: Value) -> Value {
        let args: RunCommandArgs = match parse_args(arguments) {
            Ok(args) => args,
            Err(cause) => return error_result(cause.to_string()),
        };

        let confirmation = ConfirmationRequest::new(
            "run_command",
            "SHELL",
            clip_dialog_text(&args.command),
            "Run this shell command in the project workspace?",
            None,
        );
        if let Err(cause) = self.confirm_action(confirmation).await {
            eprintln!("[tool] run_command denied by the user");
            return error_result(cause.to_string());
        }

        log_line(format!("run_command -> {}", args.command));
        match self.execute_shell(&args.command).await {
            Ok(result) => {
                let mut response = success_result(result);
                // A timed-out command still carries stdout/stderr/exit_code
                // fields, but its top-level status is a failure.
                if response.get("timed_out").and_then(Value::as_bool) == Some(true) {
                    if let Some(map) = response.as_object_mut() {
                        map.insert("ok".to_owned(), Value::Bool(false));
                    }
                }
                response
            }
            Err(cause) => {
                eprintln!("[tool] run_command failed: {cause}");
                error_result(cause.to_string())
            }
        }
    }

    async fn execute_shell(&self, command: &str) -> Result<Value, ToolError> {
        self.execute_shell_with_timeout(command, COMMAND_TIMEOUT)
            .await
    }

    async fn execute_shell_with_timeout(
        &self,
        command: &str,
        limit: Duration,
    ) -> Result<Value, ToolError> {
        let mut shell = shell_command(command);
        shell
            .current_dir(self.root.as_path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Put the shell and every process it starts into their own process
        // group. A timeout can then terminate the whole group on Unix instead
        // of only the shell.
        #[cfg(unix)]
        shell.process_group(0);

        let mut child = shell
            .spawn()
            .map_err(|cause| error(format!("failed to start shell for command: {cause}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| error("failed to capture command stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| error("failed to capture command stderr"))?;
        let child_id = child.id();

        let stdout_tail = Arc::new(Mutex::new(TailBuffer::default()));
        let stderr_tail = Arc::new(Mutex::new(TailBuffer::default()));
        let stdout_task = tokio::spawn(pump_output(stdout, Arc::clone(&stdout_tail)));
        let stderr_task = tokio::spawn(pump_output(stderr, Arc::clone(&stderr_tail)));

        let mut timed_out = false;
        let mut exit_code: Option<i32> = None;
        let mut success = false;

        match timeout(limit, child.wait()).await {
            Ok(Ok(status)) => {
                exit_code = status.code();
                success = status.success();
            }
            Ok(Err(cause)) => {
                terminate_child_tree(&mut child, child_id).await;
                let _ = timeout(Duration::from_secs(2), child.wait()).await;
                drain_pipes(stdout_task, stderr_task).await;
                return Err(error(format!("failed to wait for command: {cause}")));
            }
            Err(_) => {
                timed_out = true;
                terminate_child_tree(&mut child, child_id).await;
                let _ = timeout(Duration::from_secs(2), child.wait()).await;
            }
        }

        drain_pipes(stdout_task, stderr_task).await;

        let (stdout_text, stdout_truncated) = tail_snapshot(&stdout_tail);
        let (stderr_text, stderr_truncated) = tail_snapshot(&stderr_tail);
        let mut result = json!({
            "command": command,
            "exit_code": exit_code,
            "stdout": stdout_text,
            "stderr": stderr_text,
            "timed_out": timed_out,
            "success": success,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
        });
        if timed_out {
            result["message"] = json!(format!(
                "Command timed out after {} seconds and was terminated.",
                limit.as_secs()
            ));
        }
        Ok(result)
    }
}

#[derive(Debug)]
struct DirEntryInfo {
    name: String,
    kind: &'static str,
    rank: u8,
    size: Option<u64>,
}

struct OutlinePatterns {
    rust_impl: Regex,
    rust_fn: Regex,
    rust_type: Regex,
    python_class: Regex,
    python_def: Regex,
    cpp_template: Regex,
    cpp_type: Regex,
    js_class: Regex,
    js_function: Regex,
    js_arrow: Regex,
    cpp_function: Regex,
    js_method: Regex,
}

fn outline_patterns() -> &'static OutlinePatterns {
    static PATTERNS: OnceLock<OutlinePatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| OutlinePatterns {
        rust_impl: Regex::new(r"^\s*(?:unsafe\s+)?impl\b").expect("valid rust impl regex"),
        rust_fn: Regex::new(
            r#"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+(?:"[^"]*"\s+)?)?fn\s+[A-Za-z_]\w*"#,
        )
        .expect("valid rust fn regex"),
        rust_type: Regex::new(
            r"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?(?:unsafe\s+)?(?:struct|enum|union|trait|type)\s+[A-Za-z_]\w*",
        )
        .expect("valid rust type regex"),
        python_class: Regex::new(r"^\s*class\s+[A-Za-z_]\w*")
            .expect("valid python class regex"),
        python_def: Regex::new(r"^\s*(?:async\s+)?def\s+[A-Za-z_]\w*\s*\(")
            .expect("valid python def regex"),
        cpp_template: Regex::new(r"^\s*template\s*<").expect("valid cpp template regex"),
        cpp_type: Regex::new(
            r"^\s*(?:(?:typedef\s+)?(?:struct|class|enum(?:\s+(?:class|struct))?|union)\s+[A-Za-z_]\w*|namespace\s+[A-Za-z_]\w*(?:::\w+)*)",
        )
        .expect("valid cpp type regex"),
        js_class: Regex::new(
            r"^\s*(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?(?:class|interface|enum|type)\s+[A-Za-z_$][\w$]*",
        )
        .expect("valid js class regex"),
        js_function: Regex::new(
            r"^\s*(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:async\s+)?function\s*\*?\s*[A-Za-z_$][\w$]*\s*\(",
        )
        .expect("valid js function regex"),
        js_arrow: Regex::new(
            r"^\s*(?:export\s+)?(?:const|let|var)\s+[A-Za-z_$][\w$]*\s*(?::[^=]+)?=\s*(?:async\s+)?(?:\([^)]*\)|[A-Za-z_$][\w$]*)\s*=>",
        )
        .expect("valid js arrow regex"),
        cpp_function: Regex::new(
            r"^\s*(?:template\s*<[^>]*>\s*)?(?:(?:inline|static|virtual|explicit|constexpr|consteval|constinit|friend|extern|__inline|__forceinline|__declspec\s*\([^)]*\))\s+)*(?:[A-Za-z_]\w*(?:::\w+)*(?:\s*<[^;{}()]*>)?\s*[*&]*\s+)+(?:[A-Za-z_]\w*(?:<[^;{}()]*>)?(?:::\w+(?:<[^;{}()]*>)?)*)\s*\([^;{}]*\)\s*(?:const\s*)?(?:noexcept(?:\s*\([^)]*\))?\s*)?(?:override\s*)?(?:final\s*)?(?:->\s*[^;{]+)?[;{].*$",
        )
        .expect("valid cpp function regex"),
        js_method: Regex::new(
            r"^\s*(?:(?:public|private|protected|static|async|readonly|abstract|override|declare)\s+)*(?:get\s+|set\s+)?([A-Za-z_$][\w$]*)\s*\([^;{}]*\)\s*(?::\s*[^={;]+)?\{.*$",
        )
        .expect("valid js method regex"),
    })
}

fn is_outline_comment_line(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with("<!--")
}

fn is_js_control_keyword(name: &str) -> bool {
    matches!(
        name,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "with"
            | "function"
            | "return"
            | "throw"
            | "do"
            | "else"
            | "try"
            | "finally"
            | "case"
            | "new"
            | "typeof"
            | "delete"
            | "void"
            | "yield"
            | "await"
            | "super"
            | "import"
            | "export"
    )
}

fn is_cpp_statement_word(word: &str) -> bool {
    matches!(
        word,
        "if" | "else"
            | "for"
            | "while"
            | "switch"
            | "case"
            | "catch"
            | "try"
            | "do"
            | "return"
            | "throw"
            | "co_return"
            | "co_await"
            | "co_yield"
            | "delete"
            | "new"
            | "sizeof"
            | "alignof"
            | "decltype"
            | "using"
            | "typedef"
            | "static_assert"
            | "goto"
            | "break"
            | "continue"
    )
}

fn outline_signature(line: &str, patterns: &OutlinePatterns) -> Option<String> {
    let mut matched = patterns.rust_impl.is_match(line)
        || patterns.rust_fn.is_match(line)
        || patterns.rust_type.is_match(line)
        || patterns.python_class.is_match(line)
        || patterns.python_def.is_match(line)
        || patterns.cpp_template.is_match(line)
        || patterns.cpp_type.is_match(line)
        || patterns.js_class.is_match(line)
        || patterns.js_function.is_match(line)
        || patterns.js_arrow.is_match(line);

    if !matched && patterns.cpp_function.is_match(line) {
        let first_word = line.split_whitespace().next().unwrap_or_default();
        matched = !is_cpp_statement_word(first_word);
    }
    if !matched {
        if let Some(name) = patterns
            .js_method
            .captures(line)
            .and_then(|captures| captures.get(1))
        {
            matched = !is_js_control_keyword(name.as_str());
        }
    }

    if !matched {
        return None;
    }
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(clip_chars(&collapsed, MAX_OUTLINE_SIGNATURE_CHARS))
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    clipped.push_str("...");
    clipped
}

fn clip_dialog_text(text: &str) -> String {
    clip_chars(text.trim(), 600)
}

fn build_unified_diff_preview(old_content: &str, new_content: &str) -> String {
    let diff = TextDiff::from_lines(old_content, new_content);
    let mut unified = diff.unified_diff();
    unified.context_radius(3);
    unified.missing_newline_hint(false);
    compact_diff_preview(&unified.to_string())
}

fn compact_diff_preview(diff: &str) -> String {
    if diff.is_empty() {
        return String::new();
    }

    let mut output = String::new();
    let mut truncated = false;
    for (line_count, line) in diff.lines().enumerate() {
        if line_count >= MAX_DIFF_PREVIEW_LINES {
            truncated = true;
            break;
        }
        let clipped = clip_chars(line, MAX_DIFF_PREVIEW_LINE_CHARS);
        if output.len() + clipped.len() + 1 > MAX_DIFF_PREVIEW_BYTES {
            truncated = true;
            break;
        }
        output.push_str(&clipped);
        output.push('\n');
    }

    if truncated {
        output.push_str("... truncated ...\n");
    }
    output
}

fn build_new_file_preview(content: &str) -> String {
    if content.is_empty() {
        return "+ (empty file)\n".to_owned();
    }

    let mut output = String::new();
    for (index, line) in content.lines().enumerate() {
        if index >= MAX_NEW_FILE_PREVIEW_LINES {
            output.push_str("... truncated ...\n");
            break;
        }
        output.push('+');
        output.push_str(&clip_chars(line, MAX_DIFF_PREVIEW_LINE_CHARS));
        output.push('\n');
    }
    output
}

fn slash_relative(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn git_failure(action: &str, output: &StdOutput) -> ToolError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim().to_owned()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_owned()
    } else {
        "no output".to_owned()
    };
    let code = output
        .status
        .code()
        .map_or_else(|| "signal".to_owned(), |code| code.to_string());
    error(format!(
        "git {action} failed (exit code {code}): {}",
        clip_chars(&detail, 600)
    ))
}

fn tail_text(bytes: &[u8], limit: usize) -> (String, bool) {
    if bytes.len() <= limit {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let mut start = bytes.len() - limit;
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    (String::from_utf8_lossy(&bytes[start..]).into_owned(), true)
}

fn validate_platform_component(component: &std::ffi::OsStr) -> Result<(), ToolError> {
    #[cfg(windows)]
    {
        let text = component.to_string_lossy();
        if text.contains(':') {
            return Err(error(format!(
                "path component '{text}' contains ':', which is not allowed"
            )));
        }
        if text.ends_with('.') || text.ends_with(' ') {
            return Err(error(format!(
                "path component '{text}' ends with a dot or space, which is ambiguous on Windows"
            )));
        }
        let base = text
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '.'])
            .to_ascii_uppercase();
        let reserved = matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ) || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && matches!(base.as_bytes()[3], b'1'..=b'9'));
        if reserved {
            return Err(error(format!(
                "path component '{text}' is a reserved device name on Windows"
            )));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = component;
    }
    Ok(())
}

fn is_excluded_dir(name: &str) -> bool {
    EXCLUDED_DIR_NAMES
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
}

fn decode_text_prefix(prefix: &[u8], label: &str) -> Result<String, ToolError> {
    if prefix.contains(&0) {
        return Err(error(format!(
            "'{label}' appears to be a binary file (contains NUL bytes)"
        )));
    }
    let valid_len = match std::str::from_utf8(prefix) {
        Ok(_) => prefix.len(),
        Err(cause) if cause.error_len().is_none() => cause.valid_up_to(),
        Err(_) => return Err(error(format!("'{label}' is not valid UTF-8 text"))),
    };
    Ok(String::from_utf8_lossy(&prefix[..valid_len]).into_owned())
}

fn truncate_line(line: &str) -> String {
    if line.chars().count() <= MAX_SEARCH_LINE_CHARS {
        return line.to_owned();
    }
    let mut clipped: String = line.chars().take(MAX_SEARCH_LINE_CHARS).collect();
    clipped.push_str("... [truncated]");
    clipped
}

fn scan_file_for_matches(
    path: &Path,
    relative: &str,
    regex: &Regex,
    limit: usize,
) -> io::Result<(Vec<Value>, bool)> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut raw_line = Vec::new();
    let mut line_number = 0_usize;
    let mut found: Vec<Value> = Vec::new();
    let mut hit_limit = false;

    loop {
        raw_line.clear();
        let bytes_read = reader.read_until(b'\n', &mut raw_line)?;
        if bytes_read == 0 {
            break;
        }
        line_number += 1;

        let mut end = raw_line.len();
        if end > 0 && raw_line[end - 1] == b'\n' {
            end -= 1;
        }
        if end > 0 && raw_line[end - 1] == b'\r' {
            end -= 1;
        }
        let line_bytes = &raw_line[..end];

        // Treat NUL bytes and invalid UTF-8 as binary data and ignore the whole
        // file rather than emitting partial, misleading matches.
        if line_bytes.contains(&0) {
            return Ok((Vec::new(), false));
        }
        let Ok(line) = std::str::from_utf8(line_bytes) else {
            return Ok((Vec::new(), false));
        };

        if regex.is_match(line) {
            if found.len() >= limit {
                hit_limit = true;
                break;
            }
            found.push(json!({
                "path": relative,
                "line": line_number,
                "text": truncate_line(line),
            }));
        }
    }

    Ok((found, hit_limit))
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/D", "/S", "/C"]);
        // cmd.exe does not follow CommandLineToArgvW quoting rules. Passing the
        // command through the normal argument encoder escapes embedded quotes
        // with backslashes, which cmd.exe treats literally and which breaks
        // commands such as `git commit -m "message"` or quoted paths with spaces.
        shell.raw_arg(command);
        shell
    }
    #[cfg(not(windows))]
    {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(command);
        shell
    }
}

/// Terminates a timed-out shell and the descendants it started.
async fn terminate_child_tree(child: &mut tokio::process::Child, child_id: Option<u32>) {
    #[cfg(windows)]
    if let Some(process_id) = child_id {
        // cmd.exe does not create a Unix-style process group. taskkill /T walks
        // the parent/child tree owned by the still-running shell, so invoke it
        // before killing the shell itself.
        let mut taskkill = Command::new("taskkill.exe");
        taskkill
            .args(["/PID", &process_id.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Ok(mut killer) = taskkill.spawn() {
            let _ = timeout(Duration::from_secs(5), killer.wait()).await;
        }
    }

    #[cfg(unix)]
    if let Some(process_id) = child_id {
        if let Ok(process_group) = i32::try_from(process_id) {
            if process_group > 0 {
                kill_process_group(process_group);
            }
        }
    }

    let _ = child.start_kill();
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn kill_process_group(process_group: i32) {
    // SAFETY: kill(2) only reads the two integer arguments. A negative PID
    // targets the process group created for this command, not an arbitrary
    // single process, and no pointers or memory are involved.
    unsafe {
        libc::kill(-process_group, libc::SIGKILL);
    }
}

#[derive(Debug, Default)]
struct TailBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

impl TailBuffer {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > MAX_COMMAND_OUTPUT_BYTES {
            let excess = self.bytes.len() - MAX_COMMAND_OUTPUT_BYTES;
            self.bytes.drain(..excess);
            self.truncated = true;
        }
    }

    fn snapshot(&self) -> (String, bool) {
        let mut start = 0_usize;
        if self.truncated {
            // The retained tail may start in the middle of a UTF-8 sequence.
            while start < self.bytes.len() && (self.bytes[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
        }
        (
            String::from_utf8_lossy(&self.bytes[start..]).into_owned(),
            self.truncated,
        )
    }
}

async fn pump_output<R>(mut reader: R, sink: Arc<Mutex<TailBuffer>>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(count) => {
                if let Ok(mut tail) = sink.lock() {
                    tail.push(&buffer[..count]);
                }
            }
            Err(cause) if cause.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

async fn drain_pipe(mut handle: JoinHandle<()>) {
    if timeout(Duration::from_secs(1), &mut handle).await.is_err() {
        handle.abort();
    }
}

async fn drain_pipes(stdout: JoinHandle<()>, stderr: JoinHandle<()>) {
    let _ = tokio::join!(drain_pipe(stdout), drain_pipe(stderr));
}

fn tail_snapshot(sink: &Arc<Mutex<TailBuffer>>) -> (String, bool) {
    match sink.lock() {
        Ok(tail) => tail.snapshot(),
        Err(poisoned) => poisoned.into_inner().snapshot(),
    }
}

fn log_line(message: impl AsRef<str>) {
    println!("[tool] {}", message.as_ref());
    let _ = io::stdout().flush();
}

fn success_result(data: Value) -> Value {
    match data {
        Value::Object(mut map) => {
            map.insert("ok".to_owned(), Value::Bool(true));
            Value::Object(map)
        }
        other => json!({ "ok": true, "result": other }),
    }
}

fn error_result(message: impl Into<String>) -> Value {
    json!({ "ok": false, "error": message.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::TempDir;

    fn workspace() -> (TempDir, Tools) {
        let directory = tempfile::tempdir().expect("create temp workspace");
        let root = fs::canonicalize(directory.path()).expect("canonicalize temp workspace");
        (directory, Tools::new(root))
    }

    fn names(result: &Value) -> Vec<String> {
        result["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|entry| entry["name"].as_str().expect("entry name").to_owned())
            .collect()
    }

    #[test]
    fn normalizes_relative_paths_and_blocks_escapes() {
        assert!(Tools::normalize_relative("../outside").is_err());
        assert!(Tools::normalize_relative("src/../../outside").is_err());
        assert_eq!(
            Tools::normalize_relative("src/../lib").expect("normalize"),
            PathBuf::from("lib")
        );
        assert!(Tools::normalize_relative("")
            .expect("normalize")
            .as_os_str()
            .is_empty());
        #[cfg(unix)]
        assert!(Tools::normalize_relative("/etc/passwd").is_err());
        #[cfg(windows)]
        {
            assert!(Tools::normalize_relative("C:\\Windows\\win.ini").is_err());
            assert!(Tools::normalize_relative("\\\\server\\share\\file").is_err());
            assert!(Tools::normalize_relative("file.txt:stream").is_err());
            assert!(Tools::normalize_relative("CON").is_err());
            assert!(Tools::normalize_relative("CONOUT$").is_err());
        }
    }

    #[tokio::test]
    async fn list_dir_excludes_heavy_directories_and_rejects_traversal() {
        let (_directory, tools) = workspace();
        for directory in ["src", "target", "build", "node_modules", ".git"] {
            fs::create_dir_all(tools.root().join(directory)).expect("create test directory");
        }
        fs::write(tools.root().join("src/lib.rs"), "pub fn lib() {}").expect("write test file");
        fs::write(tools.root().join("b.txt"), "b").expect("write test file");
        fs::write(tools.root().join("A.txt"), "a").expect("write test file");

        let result = tools.execute("list_dir", json!({"path": ""})).await;
        assert_eq!(result["ok"], true);
        assert_eq!(names(&result), vec!["src", "A.txt", "b.txt"]);
        assert_eq!(result["path"], ".");
        assert_eq!(result["truncated"], false);

        let escaped = tools.execute("list_dir", json!({"path": ".."})).await;
        assert_eq!(escaped["ok"], false);
        assert!(escaped["error"]
            .as_str()
            .expect("error")
            .contains("escapes"));
    }

    #[tokio::test]
    async fn read_file_supports_ranges_and_truncates_large_files() {
        let (_directory, tools) = workspace();
        fs::write(tools.root().join("small.txt"), "one\ntwo\nthree\n").expect("write file");

        let whole = tools
            .execute("read_file", json!({"file_path": "small.txt"}))
            .await;
        assert_eq!(whole["ok"], true);
        assert_eq!(whole["content"], "one\ntwo\nthree\n");
        assert_eq!(whole["truncated"], false);

        let ranged = tools
            .execute(
                "read_file",
                json!({"file_path": "small.txt", "start_line": 2, "end_line": 2}),
            )
            .await;
        assert_eq!(ranged["ok"], true);
        assert_eq!(ranged["content"], "two");
        assert_eq!(ranged["lines_returned"], 1);

        let mut large = String::new();
        for line in 1..=4000 {
            large.push_str(&format!("line-{line:05}-{}\n", "x".repeat(30)));
        }
        assert!(large.len() > MAX_INLINE_READ_BYTES);
        fs::write(tools.root().join("large.txt"), &large).expect("write large file");

        let truncated = tools
            .execute("read_file", json!({"file_path": "large.txt"}))
            .await;
        assert_eq!(truncated["ok"], true);
        assert_eq!(truncated["truncated"], true);
        assert!(truncated["warning"]
            .as_str()
            .expect("warning")
            .contains("start_line"));
        let content = truncated["content"].as_str().expect("content");
        assert!(content.len() <= MAX_INLINE_READ_BYTES);
        assert!(content.starts_with("line-00001-"));

        let later = tools
            .execute(
                "read_file",
                json!({"file_path": "large.txt", "start_line": 2500, "end_line": 2502}),
            )
            .await;
        assert_eq!(later["ok"], true);
        assert_eq!(later["truncated"], false);
        assert_eq!(later["lines_returned"], 3);
        let content = later["content"].as_str().expect("ranged content");
        assert!(content.starts_with("line-02500-"));
        assert!(content.ends_with("line-02502-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"));

        let escaped = tools
            .execute("read_file", json!({"file_path": "../outside.txt"}))
            .await;
        assert_eq!(escaped["ok"], false);

        fs::write(tools.root().join("binary.bin"), b"hello\0world\n").expect("write binary file");
        let binary_whole = tools
            .execute("read_file", json!({"file_path": "binary.bin"}))
            .await;
        assert_eq!(binary_whole["ok"], false);
        assert!(binary_whole["error"]
            .as_str()
            .expect("error")
            .contains("binary"));
        let binary_range = tools
            .execute(
                "read_file",
                json!({"file_path": "binary.bin", "start_line": 1, "end_line": 1}),
            )
            .await;
        assert_eq!(binary_range["ok"], false);
        assert!(binary_range["error"]
            .as_str()
            .expect("error")
            .contains("binary"));
    }

    #[tokio::test]
    async fn write_file_creates_directories_and_refuses_to_escape() {
        let (directory, tools) = workspace();
        let created = tools
            .execute(
                "write_file",
                json!({"file_path": "nested/dir/file.txt", "content": "hello"}),
            )
            .await;
        assert_eq!(created["ok"], true);
        assert_eq!(created["overwritten"], false);
        assert_eq!(
            fs::read_to_string(tools.root().join("nested/dir/file.txt"))
                .expect("read created file"),
            "hello"
        );

        let overwritten = tools
            .execute(
                "write_file",
                json!({"file_path": "nested/dir/file.txt", "content": "updated"}),
            )
            .await;
        assert_eq!(overwritten["ok"], true);
        assert_eq!(overwritten["overwritten"], true);
        assert_eq!(
            fs::read_to_string(tools.root().join("nested/dir/file.txt"))
                .expect("read updated file"),
            "updated"
        );

        let escaped = tools
            .execute(
                "write_file",
                json!({"file_path": "../escaped.txt", "content": "bad"}),
            )
            .await;
        assert_eq!(escaped["ok"], false);
        let outside_name = format!(
            "{}-escaped.txt",
            directory
                .path()
                .file_name()
                .expect("temp directory name")
                .to_string_lossy()
        );
        let outside = directory
            .path()
            .parent()
            .expect("temp parent")
            .join(outside_name);
        assert!(!outside.exists());

        let directory_target = tools
            .execute(
                "write_file",
                json!({"file_path": "nested", "content": "bad"}),
            )
            .await;
        assert_eq!(directory_target["ok"], false);
    }

    #[tokio::test]
    async fn search_code_respects_gitignore_regex_subpath_and_limit() {
        let (_directory, tools) = workspace();
        fs::create_dir_all(tools.root().join("src")).expect("create src");
        fs::create_dir_all(tools.root().join("node_modules")).expect("create node_modules");
        fs::create_dir_all(tools.root().join("target")).expect("create target");
        fs::write(
            tools.root().join("src/main.rs"),
            "fn main() {\n    println!(\"needle\");\n}\n",
        )
        .expect("write source");
        fs::write(tools.root().join("ignored.txt"), "needle\n").expect("write ignored");
        fs::write(tools.root().join(".gitignore"), "ignored.txt\n").expect("write gitignore");
        fs::write(tools.root().join("node_modules/pkg.js"), "needle\n").expect("write module");
        fs::write(tools.root().join("target/generated.rs"), "needle\n").expect("write target");

        let plain = tools
            .execute("search_code", json!({"query": "needle"}))
            .await;
        assert_eq!(plain["ok"], true);
        assert_eq!(plain["match_count"], 1);
        assert_eq!(plain["limit_reached"], false);
        assert_eq!(plain["matches"][0]["path"], "src/main.rs");
        assert_eq!(plain["matches"][0]["line"], 2);

        let regex = tools
            .execute(
                "search_code",
                json!({"query": r"fn\s+main", "subpath": "src"}),
            )
            .await;
        assert_eq!(regex["ok"], true);
        assert_eq!(regex["match_count"], 1);
        assert_eq!(regex["matches"][0]["path"], "src/main.rs");
        assert_eq!(regex["matches"][0]["line"], 1);

        let invalid = tools
            .execute("search_code", json!({"query": "(unclosed"}))
            .await;
        assert_eq!(invalid["ok"], false);
        assert!(invalid["error"]
            .as_str()
            .expect("error")
            .contains("regular expression"));

        let escaped = tools
            .execute("search_code", json!({"query": "needle", "subpath": ".."}))
            .await;
        assert_eq!(escaped["ok"], false);

        let mut many = String::new();
        for _ in 0..60 {
            many.push_str("item\n");
        }
        fs::write(tools.root().join("many.txt"), many).expect("write many");
        let limited = tools.execute("search_code", json!({"query": "item"})).await;
        assert_eq!(limited["ok"], true);
        assert_eq!(limited["match_count"], MAX_SEARCH_MATCHES);
        assert_eq!(limited["limit_reached"], true);

        // Exactly 50 matches is not truncation: no 51st match exists.
        let mut exactly_fifty = String::new();
        for _ in 0..MAX_SEARCH_MATCHES {
            exactly_fifty.push_str("exactly-fifty\n");
        }
        fs::write(tools.root().join("fifty.txt"), exactly_fifty).expect("write fifty");
        let exact = tools
            .execute("search_code", json!({"query": "exactly-fifty"}))
            .await;
        assert_eq!(exact["ok"], true);
        assert_eq!(exact["match_count"], MAX_SEARCH_MATCHES);
        assert_eq!(exact["limit_reached"], false);

        // Explicitly naming a normally skipped directory still searches it.
        let direct_target = tools
            .execute(
                "search_code",
                json!({"query": "needle", "subpath": "target"}),
            )
            .await;
        assert_eq!(direct_target["ok"], true);
        assert_eq!(direct_target["match_count"], 1);
        assert_eq!(direct_target["matches"][0]["path"], "target/generated.rs");
    }

    #[tokio::test]
    async fn run_command_captures_output_cwd_and_exit_code() {
        let (_directory, tools) = workspace();
        #[cfg(windows)]
        let command = "echo hello && echo marker>cmd_created.txt && exit /b 3";
        #[cfg(not(windows))]
        let command = "echo hello && printf marker > cmd_created.txt && exit 3";

        let result = tools
            .execute("run_command", json!({"command": command}))
            .await;
        assert_eq!(result["ok"], true);
        assert_eq!(result["timed_out"], false);
        assert_eq!(result["success"], false);
        assert_eq!(result["exit_code"], 3);
        assert!(result["stdout"].as_str().expect("stdout").contains("hello"));
        assert_eq!(
            fs::read_to_string(tools.root().join("cmd_created.txt"))
                .expect("command cwd file")
                .trim(),
            "marker"
        );
    }

    #[tokio::test]
    async fn run_command_preserves_quotes_and_paths_with_spaces() {
        let (_directory, tools) = workspace();
        #[cfg(windows)]
        let command = r#"mkdir "quoted dir" && echo quoted-ok>"quoted dir\quoted file.txt" && type "quoted dir\quoted file.txt""#;
        #[cfg(not(windows))]
        let command = r#"mkdir -p "quoted dir" && printf quoted-ok > "quoted dir/quoted file.txt" && cat "quoted dir/quoted file.txt""#;

        let result = tools
            .execute("run_command", json!({"command": command}))
            .await;
        assert_eq!(
            result["ok"],
            true,
            "stderr: {}",
            result["stderr"].as_str().unwrap_or("")
        );
        assert_eq!(result["exit_code"], 0);
        assert!(result["stdout"]
            .as_str()
            .expect("stdout")
            .contains("quoted-ok"));
        let content = fs::read_to_string(tools.root().join("quoted dir").join("quoted file.txt"))
            .expect("read quoted file");
        assert_eq!(content.trim(), "quoted-ok");
    }

    #[tokio::test]
    async fn edit_file_requires_exactly_one_match() {
        let (_directory, tools) = workspace();
        fs::write(tools.root().join("edit.txt"), "alpha\nbeta\ngamma\nbeta\n")
            .expect("write test file");

        let missing = tools
            .execute(
                "edit_file",
                json!({"file_path": "edit.txt", "old_text": "missing", "new_text": "x"}),
            )
            .await;
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["error"], "old_text not found in file");

        let multiple = tools
            .execute(
                "edit_file",
                json!({"file_path": "edit.txt", "old_text": "beta", "new_text": "BETA"}),
            )
            .await;
        assert_eq!(multiple["ok"], false);
        assert_eq!(
            multiple["error"],
            "old_text matched multiple times; include more surrounding context lines to make it unique"
        );
        assert_eq!(
            fs::read_to_string(tools.root().join("edit.txt")).expect("read unchanged file"),
            "alpha\nbeta\ngamma\nbeta\n"
        );

        let single = tools
            .execute(
                "edit_file",
                json!({
                    "file_path": "edit.txt",
                    "old_text": "alpha\nbeta",
                    "new_text": "ALPHA\nBETA"
                }),
            )
            .await;
        assert_eq!(single["ok"], true);
        assert_eq!(single["replacements"], 1);
        assert_eq!(
            fs::read_to_string(tools.root().join("edit.txt")).expect("read edited file"),
            "ALPHA\nBETA\ngamma\nbeta\n"
        );

        let empty_needle = tools
            .execute(
                "edit_file",
                json!({"file_path": "edit.txt", "old_text": "", "new_text": "x"}),
            )
            .await;
        assert_eq!(empty_needle["ok"], false);
        assert!(empty_needle["error"]
            .as_str()
            .expect("error")
            .contains("old_text"));

        let escaped = tools
            .execute(
                "edit_file",
                json!({"file_path": "../outside.txt", "old_text": "a", "new_text": "b"}),
            )
            .await;
        assert_eq!(escaped["ok"], false);
    }

    #[tokio::test]
    async fn get_outline_extracts_rust_and_cpp_declarations() {
        let (_directory, tools) = workspace();
        let rust_source = r#"pub struct Widget<T> {
    value: T,
}
impl<T> Widget<T> {
    pub fn new(value: T) -> Self {
        Self { value }
    }
    async fn run(&self) {}
}
pub trait Runner {
    fn run(&self);
}
pub type Alias = Widget<i32>;
fn helper(x: i32) -> i32 {
    if x > 0 {
        return x;
    }
    return x + 1;
}
// fn commented_out() {}
"#;
        fs::write(tools.root().join("sample.rs"), rust_source).expect("write Rust sample");
        let rust = tools
            .execute("get_outline", json!({"file_path": "sample.rs"}))
            .await;
        assert_eq!(rust["ok"], true);
        let entries = rust["outline"].as_array().expect("outline array");
        let lines: Vec<u64> = entries
            .iter()
            .map(|entry| entry["line"].as_u64().expect("line"))
            .collect();
        assert_eq!(lines, vec![1, 4, 5, 8, 10, 11, 13, 14]);
        assert_eq!(entries[0]["signature"], "pub struct Widget<T> {");
        assert_eq!(entries[1]["signature"], "impl<T> Widget<T> {");
        assert_eq!(entries[2]["signature"], "pub fn new(value: T) -> Self {");
        assert_eq!(entries[3]["signature"], "async fn run(&self) {}");
        assert_eq!(entries[4]["signature"], "pub trait Runner {");
        assert_eq!(entries[5]["signature"], "fn run(&self);");
        assert_eq!(entries[6]["signature"], "pub type Alias = Widget<i32>;");
        assert_eq!(entries[7]["signature"], "fn helper(x: i32) -> i32 {");
        assert_eq!(rust["truncated"], false);

        let cpp_source = r#"namespace demo {
template <typename T>
class Box {
public:
    inline T get() const { return value_; }
    void set(const T& value) { value_ = value; }
private:
    T value_;
};
inline int add(int a, int b) { return a + b; }
int Box<int>::count() const { return 0; }
}
"#;
        fs::write(tools.root().join("sample.cpp"), cpp_source).expect("write C++ sample");
        let cpp = tools
            .execute("get_outline", json!({"file_path": "sample.cpp"}))
            .await;
        assert_eq!(cpp["ok"], true);
        let entries = cpp["outline"].as_array().expect("outline array");
        let lines: Vec<u64> = entries
            .iter()
            .map(|entry| entry["line"].as_u64().expect("line"))
            .collect();
        assert_eq!(lines, vec![1, 2, 3, 5, 6, 10, 11]);
        assert!(entries
            .iter()
            .all(|entry| !entry["signature"].as_str().unwrap().starts_with("private")));
        assert_eq!(
            entries[4]["signature"],
            "void set(const T& value) { value_ = value; }"
        );
        assert_eq!(
            entries[6]["signature"],
            "int Box<int>::count() const { return 0; }"
        );

        let escaped = tools
            .execute("get_outline", json!({"file_path": "../outside.rs"}))
            .await;
        assert_eq!(escaped["ok"], false);

        let mut many = String::new();
        for index in 0..(MAX_OUTLINE_ENTRIES + 5) {
            many.push_str(&format!("fn generated_{index}() {{}}\n"));
        }
        fs::write(tools.root().join("many.rs"), many).expect("write many functions");
        let many_result = tools
            .execute("get_outline", json!({"file_path": "many.rs"}))
            .await;
        assert_eq!(many_result["ok"], true);
        assert_eq!(many_result["count"], MAX_OUTLINE_ENTRIES);
        assert_eq!(many_result["truncated"], true);
    }

    #[tokio::test]
    async fn manage_file_deletes_and_moves_within_the_workspace() {
        let (_directory, tools) = workspace();
        fs::create_dir_all(tools.root().join("empty_dir")).expect("create empty dir");
        fs::create_dir_all(tools.root().join("full_dir")).expect("create full dir");
        fs::write(tools.root().join("full_dir/keep.txt"), "keep").expect("write kept file");
        fs::write(tools.root().join("old.txt"), "move me").expect("write move source");

        fs::write(tools.root().join("delete_me.txt"), "bye").expect("write delete target");
        let deleted_file = tools
            .execute(
                "manage_file",
                json!({"action": "delete", "source_path": "delete_me.txt"}),
            )
            .await;
        assert_eq!(deleted_file["ok"], true);
        assert_eq!(deleted_file["kind"], "file");
        assert!(!tools.root().join("delete_me.txt").exists());

        let deleted_dir = tools
            .execute(
                "manage_file",
                json!({"action": "delete", "source_path": "empty_dir"}),
            )
            .await;
        assert_eq!(deleted_dir["ok"], true);
        assert_eq!(deleted_dir["kind"], "directory");
        assert!(!tools.root().join("empty_dir").exists());

        let non_empty = tools
            .execute(
                "manage_file",
                json!({"action": "delete", "source_path": "full_dir"}),
            )
            .await;
        assert_eq!(non_empty["ok"], false);
        assert!(non_empty["error"]
            .as_str()
            .expect("error")
            .contains("not empty"));
        assert!(tools.root().join("full_dir/keep.txt").exists());

        let root_delete = tools
            .execute(
                "manage_file",
                json!({"action": "delete", "source_path": "."}),
            )
            .await;
        assert_eq!(root_delete["ok"], false);

        let moved = tools
            .execute(
                "manage_file",
                json!({
                    "action": "move",
                    "source_path": "old.txt",
                    "dest_path": "nested/dir/renamed.txt"
                }),
            )
            .await;
        assert_eq!(moved["ok"], true);
        assert!(!tools.root().join("old.txt").exists());
        assert_eq!(
            fs::read_to_string(tools.root().join("nested/dir/renamed.txt"))
                .expect("read moved file"),
            "move me"
        );

        let moved_dir = tools
            .execute(
                "manage_file",
                json!({
                    "action": "move",
                    "source_path": "full_dir",
                    "dest_path": "nested/moved_dir"
                }),
            )
            .await;
        assert_eq!(moved_dir["ok"], true);
        assert!(tools.root().join("nested/moved_dir/keep.txt").is_file());

        let into_self = tools
            .execute(
                "manage_file",
                json!({
                    "action": "move",
                    "source_path": "nested",
                    "dest_path": "nested/inside"
                }),
            )
            .await;
        assert_eq!(into_self["ok"], false);

        let missing_destination = tools
            .execute(
                "manage_file",
                json!({"action": "move", "source_path": "nested/dir/renamed.txt"}),
            )
            .await;
        assert_eq!(missing_destination["ok"], false);

        let existing_destination = tools
            .execute(
                "manage_file",
                json!({
                    "action": "move",
                    "source_path": "nested/dir/renamed.txt",
                    "dest_path": "nested/moved_dir/keep.txt"
                }),
            )
            .await;
        assert_eq!(existing_destination["ok"], false);

        fs::write(tools.root().join("escape.txt"), "safe").expect("write escape test file");
        for arguments in [
            json!({"action": "move", "source_path": "escape.txt", "dest_path": "../outside.txt"}),
            json!({"action": "move", "source_path": "../outside.txt", "dest_path": "x.txt"}),
            json!({"action": "delete", "source_path": "../outside.txt"}),
            json!({"action": "unknown", "source_path": "escape.txt"}),
        ] {
            let result = tools.execute("manage_file", arguments).await;
            assert_eq!(result["ok"], false);
        }
        assert!(tools.root().join("escape.txt").is_file());
    }

    #[tokio::test]
    async fn git_diff_reports_changes_and_reverts_a_file() {
        let (_directory, tools) = workspace();
        let git_available = StdCommand::new("git")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !git_available {
            return;
        }

        let git = |arguments: &[&str]| {
            let output = StdCommand::new("git")
                .args(arguments)
                .current_dir(tools.root())
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {arguments:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "agent@example.invalid"]);
        git(&["config", "user.name", "Agent Tests"]);
        fs::write(tools.root().join("tracked.txt"), "before\n").expect("write tracked file");
        git(&["add", "tracked.txt"]);
        git(&["commit", "-q", "-m", "initial"]);

        fs::write(tools.root().join("tracked.txt"), "after\n").expect("modify tracked file");
        let diff = tools
            .execute("git_diff", json!({"file_path": "tracked.txt"}))
            .await;
        assert_eq!(diff["ok"], true);
        assert!(diff["status"]
            .as_str()
            .expect("status")
            .contains("tracked.txt"));
        let patch = diff["diff"].as_str().expect("diff");
        assert!(patch.contains("-before"));
        assert!(patch.contains("+after"));
        assert_eq!(diff["diff_truncated"], false);

        let missing_path = tools.execute("git_diff", json!({"revert": true})).await;
        assert_eq!(missing_path["ok"], false);
        assert!(missing_path["error"]
            .as_str()
            .expect("error")
            .contains("file_path"));

        let escaped = tools
            .execute(
                "git_diff",
                json!({"file_path": "../outside.txt", "revert": true}),
            )
            .await;
        assert_eq!(escaped["ok"], false);

        let reverted = tools
            .execute(
                "git_diff",
                json!({"file_path": "tracked.txt", "revert": true}),
            )
            .await;
        assert_eq!(reverted["ok"], true);
        assert_eq!(reverted["reverted"], "tracked.txt");
        let reverted_contents =
            fs::read_to_string(tools.root().join("tracked.txt")).expect("read reverted file");
        assert_eq!(reverted_contents.replace("\r\n", "\n"), "before\n");
    }

    #[tokio::test]
    async fn confirmation_handler_blocks_denied_destructive_calls() {
        let (_directory, tools) = workspace();
        fs::write(tools.root().join("guard.txt"), "original\n").expect("write guard file");
        let prompts: Arc<Mutex<Vec<ConfirmationRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let allow = Arc::new(AtomicBool::new(false));
        let prompts_for_handler = Arc::clone(&prompts);
        let allow_for_handler = Arc::clone(&allow);
        let handler: ConfirmHandler = Arc::new(move |request| {
            prompts_for_handler
                .lock()
                .expect("prompt lock")
                .push(request);
            let allow = Arc::clone(&allow_for_handler);
            Box::pin(async move { allow.load(Ordering::SeqCst) })
        });
        let confirmed = Tools::with_confirmation(tools.root().to_path_buf(), handler);

        let read = confirmed
            .execute("read_file", json!({"file_path": "guard.txt"}))
            .await;
        assert_eq!(read["ok"], true);
        assert!(prompts.lock().expect("prompt lock").is_empty());

        let write = confirmed
            .execute(
                "write_file",
                json!({"file_path": "guard.txt", "content": "overwritten\n"}),
            )
            .await;
        assert_eq!(write["ok"], false);
        assert!(write["error"].as_str().expect("error").contains("denied"));
        assert_eq!(
            fs::read_to_string(tools.root().join("guard.txt")).expect("read unchanged guard"),
            "original\n"
        );

        let edit = confirmed
            .execute(
                "edit_file",
                json!({"file_path": "guard.txt", "old_text": "original", "new_text": "changed"}),
            )
            .await;
        assert_eq!(edit["ok"], false);
        let delete = confirmed
            .execute(
                "manage_file",
                json!({"action": "delete", "source_path": "guard.txt"}),
            )
            .await;
        assert_eq!(delete["ok"], false);
        let git_revert = confirmed
            .execute(
                "git_diff",
                json!({"file_path": "guard.txt", "revert": true}),
            )
            .await;
        assert_eq!(git_revert["ok"], false);
        let command = confirmed
            .execute(
                "run_command",
                json!({"command": "echo should-not-run>prompt_cancelled.txt"}),
            )
            .await;
        assert_eq!(command["ok"], false);
        assert!(!tools.root().join("prompt_cancelled.txt").exists());
        assert!(tools.root().join("guard.txt").is_file());
        assert_eq!(prompts.lock().expect("prompt lock").len(), 5);
        let recorded = prompts.lock().expect("prompt lock").clone();
        let write_request = recorded
            .iter()
            .find(|request| request.tool_name == "write_file")
            .expect("write confirmation");
        assert_eq!(write_request.action_badge, "WRITE");
        assert_eq!(write_request.summary, "guard.txt");
        assert!(write_request.details.contains("Overwrite"));
        let write_diff = write_request
            .diff_preview
            .as_deref()
            .expect("write diff preview");
        assert!(write_diff.contains("-original"));
        assert!(write_diff.contains("+overwritten"));

        let edit_request = recorded
            .iter()
            .find(|request| request.tool_name == "edit_file")
            .expect("edit confirmation");
        assert_eq!(edit_request.action_badge, "EDIT");
        let edit_diff = edit_request
            .diff_preview
            .as_deref()
            .expect("edit diff preview");
        assert!(edit_diff.contains("-original"));
        assert!(edit_diff.contains("+changed"));

        let delete_request = recorded
            .iter()
            .find(|request| request.tool_name == "manage_file")
            .expect("delete confirmation");
        assert_eq!(delete_request.action_badge, "DELETE");
        assert_eq!(delete_request.diff_preview, None);

        let revert_request = recorded
            .iter()
            .find(|request| request.tool_name == "git_diff")
            .expect("revert confirmation");
        assert_eq!(revert_request.action_badge, "REVERT");
        assert!(revert_request.details.contains("git checkout --"));
        assert_eq!(revert_request.diff_preview, None);

        let shell_request = recorded
            .iter()
            .find(|request| request.tool_name == "run_command")
            .expect("shell confirmation");
        assert_eq!(shell_request.action_badge, "SHELL");
        assert!(shell_request.summary.contains("echo should-not-run"));
        assert!(shell_request.details.contains("shell command"));
        assert_eq!(shell_request.diff_preview, None);

        allow.store(true, Ordering::SeqCst);
        let allowed = confirmed
            .execute(
                "write_file",
                json!({"file_path": "guard.txt", "content": "confirmed\n"}),
            )
            .await;
        assert_eq!(allowed["ok"], true);
        assert_eq!(
            fs::read_to_string(tools.root().join("guard.txt")).expect("read confirmed file"),
            "confirmed\n"
        );
    }

    #[test]
    fn diff_previews_are_compact_and_truncated() {
        let old = (1..=10)
            .map(|index| format!("line-{index}\n"))
            .collect::<String>();
        let new = old.replace("line-5\n", "changed-5\n");
        let diff = build_unified_diff_preview(&old, &new);
        assert!(diff.contains("@@"));
        assert!(diff.contains("-line-5"));
        assert!(diff.contains("+changed-5"));
        assert!(diff.contains(" line-4"));
        assert!(diff.contains(" line-6"));
        assert!(!diff.contains("... truncated ..."));

        let old_large = (1..=300)
            .map(|index| format!("old-{index}\n"))
            .collect::<String>();
        let new_large = (1..=300)
            .map(|index| format!("new-{index}\n"))
            .collect::<String>();
        let large_diff = build_unified_diff_preview(&old_large, &new_large);
        assert!(large_diff.ends_with("... truncated ...\n"));
        assert_eq!(large_diff.lines().count(), MAX_DIFF_PREVIEW_LINES + 1);

        let new_file = (1..=40)
            .map(|index| format!("new line {index}\n"))
            .collect::<String>();
        let preview = build_new_file_preview(&new_file);
        let preview_lines = preview.lines().collect::<Vec<_>>();
        assert_eq!(preview_lines.len(), MAX_NEW_FILE_PREVIEW_LINES + 1);
        assert_eq!(preview_lines[0], "+new line 1");
        assert_eq!(preview_lines[29], "+new line 30");
        assert_eq!(preview_lines[30], "... truncated ...");
        assert_eq!(build_new_file_preview("one\ntwo\n"), "+one\n+two\n");
        assert_eq!(build_new_file_preview(""), "+ (empty file)\n");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_terminates_descendant_process_tree() {
        let (_directory, tools) = workspace();
        // The nested cmd.exe outlives the outer shell unless the whole process
        // tree is terminated; after roughly one second it would write a marker.
        let command = r#"cmd /C "ping -n 2 127.0.0.1 >nul & echo alive>orphan_marker.txt""#;
        let result = tools
            .execute_shell_with_timeout(command, Duration::from_millis(200))
            .await
            .expect("shell result");
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["exit_code"], Value::Null);

        tokio::time::sleep(Duration::from_millis(2200)).await;
        assert!(
            !tools.root().join("orphan_marker.txt").exists(),
            "a descendant process survived the timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_terminates_descendant_process_tree() {
        let (_directory, tools) = workspace();
        let command = "sh -c 'sleep 1; echo alive > orphan_marker.txt' & wait";
        let result = tools
            .execute_shell_with_timeout(command, Duration::from_millis(200))
            .await
            .expect("shell result");
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["exit_code"], Value::Null);

        tokio::time::sleep(Duration::from_millis(2200)).await;
        assert!(
            !tools.root().join("orphan_marker.txt").exists(),
            "a descendant process survived the timeout"
        );
    }

    #[tokio::test]
    async fn unknown_tools_and_bad_arguments_return_structured_errors() {
        let (_directory, tools) = workspace();
        let unknown = tools.execute("does_not_exist", json!({})).await;
        assert_eq!(unknown["ok"], false);
        assert!(unknown["error"]
            .as_str()
            .expect("error")
            .contains("unknown tool"));

        let bad_args = tools.execute("read_file", json!({})).await;
        assert_eq!(bad_args["ok"], false);
        assert!(bad_args["error"]
            .as_str()
            .expect("error")
            .contains("invalid arguments"));
    }

    #[test]
    fn tail_buffer_keeps_last_bytes_and_drops_partial_utf8_lead() {
        let mut tail = TailBuffer::default();
        let mut chunk = "a".repeat(10);
        chunk.push_str(&"é".repeat(10_000));
        chunk.push('x'); // Makes the cutoff land inside a two-byte character.
        tail.push(chunk.as_bytes());
        assert!(tail.truncated);
        assert_eq!(tail.bytes.len(), MAX_COMMAND_OUTPUT_BYTES);

        let (text, truncated) = tail.snapshot();
        assert!(truncated);
        assert!(text.ends_with('x'));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.len() <= MAX_COMMAND_OUTPUT_BYTES);
    }
}
