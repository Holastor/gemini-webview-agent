//! Local tool implementations exposed to Google AI Studio.
//!
//! Every filesystem operation is resolved against a canonical workspace root and
//! rejects absolute paths, `..` escapes, symlinks, and (on Windows) reserved or
//! ambiguous path components. Tool results are returned as JSON values so the
//! web bridge can place them directly into AI Studio's function-response fields.

use std::{
    fmt,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use ignore::WalkBuilder;
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{io::AsyncReadExt, process::Command, task::JoinHandle, time::timeout};

/// Maximum number of bytes returned by `read_file` when no line range is given.
const MAX_INLINE_READ_BYTES: usize = 100 * 1024;
/// Maximum number of results returned by a single `search_code` call.
const MAX_SEARCH_MATCHES: usize = 50;
/// How long `run_command` may run before it is terminated.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Only the last 15 KiB of each command output stream is returned.
const MAX_COMMAND_OUTPUT_BYTES: usize = 15 * 1024;
/// Large/binary-ish files are not worth scanning line by line for code search.
const MAX_SEARCH_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Matching lines are clipped to this many characters in search results.
const MAX_SEARCH_LINE_CHARS: usize = 500;
/// Upper bound for one directory listing.
const MAX_LIST_ENTRIES: usize = 1000;
/// Heavy/generated directories hidden from `list_dir` and code search.
const EXCLUDED_DIR_NAMES: [&str; 4] = [".git", "target", "build", "node_modules"];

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

/// A cheap-to-clone handle to the local workspace tools.
#[derive(Clone, Debug)]
pub struct Tools {
    root: Arc<PathBuf>,
}

impl Tools {
    /// Creates a tool executor for an already canonicalized workspace root.
    pub fn new(canonical_root: PathBuf) -> Self {
        Self {
            root: Arc::new(canonical_root),
        }
    }

    /// Canonical workspace root shared by every tool invocation.
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// Executes a single function call. This method never panics for bad model
    /// input; failures are represented as `{"ok": false, "error": "..."}`.
    pub async fn execute(&self, name: &str, arguments: Value) -> Value {
        match name {
            "run_command" => self.run_command(arguments).await,
            "list_dir" | "read_file" | "write_file" | "search_code" => {
                let tools = self.clone();
                let tool_name = name.to_owned();
                match tokio::task::spawn_blocking(move || {
                    tools.execute_blocking(&tool_name, arguments)
                })
                .await
                {
                    Ok(result) => result,
                    Err(cause) => error_result(format!("tool '{name}' task failed: {cause}")),
                }
            }
            other => error_result(format!("unknown tool '{other}'")),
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
