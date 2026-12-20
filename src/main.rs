//! Native desktop wrapper that turns Google AI Studio into a local coding agent.
//!
//! The UI thread owns the `tao` window and `wry` WebView. IPC messages arrive
//! synchronously on that thread and are immediately handed to Tokio; completed
//! tool batches are sent back to the UI thread through an `EventLoopProxy` so
//! JavaScript is only evaluated on the thread that owns the WebView.

// A single narrowly scoped Unix-only unsafe call is used to signal a timed-out
// command's process group; everything else in this crate is safe Rust.
#![deny(unsafe_code)]

mod tools;

use std::{
    collections::HashSet,
    env,
    error::Error,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{json, Value};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::WindowBuilder,
};
use tokio::{runtime::Handle, task::JoinSet};
use tools::Tools;
use wry::{WebContext, WebViewBuilder};

const APP_TITLE: &str = "Google AI Studio - Local Agent";
/// Google AI Studio's application origin. The injected bridge and IPC handler
/// accept exactly this HTTPS host, so other Google properties cannot run local
/// tools through the WebView.
const AI_STUDIO_URL: &str = "https://aistudio.google.com/";
const AI_STUDIO_HOST: &str = "aistudio.google.com";
const BRIDGE_SCRIPT: &str = include_str!("bridge.js");
const WEBVIEW_DATA_DIR_NAME: &str = "webview_data";
const CHROME_VERSION: &str = "159.0.0.0";
const MAX_REQUESTS_PER_BATCH: usize = 256;
const MAX_IDENTIFIER_LEN: usize = 128;

enum UserEvent {
    DeliverBatch { payload: Value },
}

#[derive(Debug, Deserialize)]
struct BridgeBatchMessage {
    #[serde(rename = "type")]
    kind: String,
    batch_id: String,
    requests: Vec<ToolCallRequest>,
}

#[derive(Debug, Deserialize)]
struct ToolCallRequest {
    request_id: String,
    name: String,
    #[serde(default = "empty_arguments")]
    arguments: Value,
}

fn empty_arguments() -> Value {
    json!({})
}

fn main() {
    if let Err(cause) = run() {
        eprintln!("[fatal] {cause}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    if arguments
        .iter()
        .any(|argument| argument == "-h" || argument == "--help")
    {
        print_usage();
        return Ok(());
    }
    if arguments.len() > 1 {
        print_usage();
        return Err("too many command-line arguments".into());
    }

    let requested_root = arguments
        .into_iter()
        .next()
        .unwrap_or_else(|| OsString::from("."));
    let workspace_root = canonicalize_workspace(&requested_root)?;
    // The profile must live next to the executable, independent of whichever
    // directory the launcher was started from.
    let webview_data_dir = webview_data_dir()?;
    let user_agent = desktop_chrome_user_agent();
    let tools = Tools::new(workspace_root);

    println!("[agent] Workspace root: {}", tools.root().display());
    println!("[agent] WebView profile: {}", webview_data_dir.display());
    println!("[agent] Start URL: {AI_STUDIO_URL}");
    println!("[agent] User-Agent: {user_agent}");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("aistudio-agent")
        .enable_all()
        .build()
        .map_err(|cause| format!("failed to create the Tokio runtime: {cause}"))?;
    let runtime_handle = runtime.handle().clone();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title(APP_TITLE)
        .with_inner_size(LogicalSize::new(1440.0, 960.0))
        .with_min_inner_size(LogicalSize::new(900.0, 600.0))
        .build(&event_loop)?;

    let mut web_context = WebContext::new(Some(webview_data_dir));
    let ipc_tools = tools.clone();
    let ipc_runtime = runtime_handle;
    let ipc_proxy = proxy.clone();

    let builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(AI_STUDIO_URL)
        .with_user_agent(user_agent)
        .with_initialization_script(BRIDGE_SCRIPT)
        .with_ipc_handler(move |request| {
            let uri = request.uri();
            handle_ipc_batch(
                request.body(),
                uri.scheme_str(),
                uri.host(),
                &ipc_tools,
                &ipc_runtime,
                &ipc_proxy,
            );
        });

    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        // Building inside tao's GTK container supports both X11 and Wayland.
        let container = window
            .default_vbox()
            .ok_or("tao window does not expose a default GTK container")?;
        builder.build_gtk(container)?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        // Keep the runtime, profile context, and native window alive for the
        // entire lifetime of the event loop.
        let _keep_window_alive = &window;
        let _keep_runtime_alive = &runtime;
        let _keep_web_context_alive = &web_context;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::DeliverBatch { payload }) => {
                if let Err(cause) = evaluate_delivery(&webview, &payload) {
                    eprintln!("[bridge] failed to deliver tool results: {cause}");
                }
            }
            _ => {}
        }
    });
}

fn print_usage() {
    println!(
        "{APP_TITLE}

USAGE:
    aistudio-local-agent [PROJECT_DIR]

ARGUMENTS:
    PROJECT_DIR    Workspace root for the local tools (default: current directory)

OPTIONS:
    -h, --help     Show this help

The WebView profile (cookies, Google session, caches) is stored in
'{WEBVIEW_DATA_DIR_NAME}' next to the executable."
    );
}

fn canonicalize_workspace(requested: &OsString) -> Result<PathBuf, Box<dyn Error>> {
    let requested_path = Path::new(requested);
    let canonical = fs::canonicalize(requested_path).map_err(|cause| {
        format!(
            "cannot open project directory '{}': {cause}",
            requested_path.display()
        )
    })?;
    let metadata = fs::metadata(&canonical).map_err(|cause| {
        format!(
            "cannot inspect project directory '{}': {cause}",
            canonical.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!("project path '{}' is not a directory", canonical.display()).into());
    }
    Ok(canonical)
}

fn webview_data_dir() -> Result<PathBuf, Box<dyn Error>> {
    let executable = env::current_exe()
        .map_err(|cause| format!("cannot locate the current executable: {cause}"))?;
    let executable_directory = executable
        .parent()
        .ok_or("cannot locate the directory containing the executable")?;
    let primary = executable_directory.join(WEBVIEW_DATA_DIR_NAME);
    let fallback = user_data_root().map(|root| {
        root.join("aistudio-local-agent")
            .join(WEBVIEW_DATA_DIR_NAME)
    });
    ensure_profile_dir(primary, fallback)
}

/// Creates the WebView profile next to the executable. If that location is not
/// writable (for example, the executable was installed under Program Files or
/// /usr/local/bin), fall back to a per-user data directory instead of failing
/// to start.
fn ensure_profile_dir(
    primary: PathBuf,
    fallback: Option<PathBuf>,
) -> Result<PathBuf, Box<dyn Error>> {
    match prepare_profile_dir(&primary) {
        Ok(()) => Ok(primary),
        Err(primary_error) => {
            let Some(fallback) = fallback else {
                return Err(format!(
                    "cannot create WebView data directory '{}': {primary_error}",
                    primary.display()
                )
                .into());
            };
            eprintln!(
                "[agent] Warning: cannot use WebView profile '{}': {primary_error}. Falling back to '{}'.",
                primary.display(),
                fallback.display()
            );
            prepare_profile_dir(&fallback).map_err(|fallback_error| {
                format!(
                    "cannot create WebView data directory '{}' ({primary_error}) or fallback '{}' ({fallback_error})",
                    primary.display(),
                    fallback.display()
                )
            })?;
            Ok(fallback)
        }
    }
}

fn prepare_profile_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    // create_dir_all also succeeds for an existing directory that is not
    // writable. Probe with a real file so the fallback is used in that case.
    let probe = path.join(format!(
        ".aistudio-local-agent-write-test-{}",
        std::process::id()
    ));
    fs::write(&probe, b"")?;
    let _ = fs::remove_file(probe);
    Ok(())
}

fn user_data_root() -> Option<PathBuf> {
    let non_empty = |value: OsString| (!value.is_empty()).then_some(value);
    if cfg!(target_os = "windows") {
        env::var_os("LOCALAPPDATA")
            .and_then(non_empty)
            .map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env::var_os("HOME").and_then(non_empty).map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
    } else {
        env::var_os("XDG_DATA_HOME")
            .and_then(non_empty)
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .and_then(non_empty)
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            })
    }
}

fn desktop_chrome_user_agent() -> String {
    let platform = if cfg!(target_os = "windows") {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else {
        "X11; Linux x86_64"
    };
    format!(
        "Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{CHROME_VERSION} Safari/537.36"
    )
}

fn is_ai_studio_host(host: &str) -> bool {
    host.trim_end_matches('.')
        .eq_ignore_ascii_case(AI_STUDIO_HOST)
}

fn handle_ipc_batch(
    body: &str,
    scheme: Option<&str>,
    host: Option<&str>,
    tools: &Tools,
    runtime: &Handle,
    proxy: &EventLoopProxy<UserEvent>,
) {
    // Defense in depth: the injected script already restricts itself to the AI
    // Studio origin, but any other page must never be able to execute local
    // tools by calling window.ipc.postMessage directly.
    if scheme != Some("https") || !host.is_some_and(is_ai_studio_host) {
        eprintln!(
            "[bridge] rejected IPC message from an untrusted origin (scheme={scheme:?}, host={host:?})"
        );
        return;
    }

    let message: BridgeBatchMessage = match serde_json::from_str(body) {
        Ok(message) => message,
        Err(cause) => {
            eprintln!("[bridge] ignoring malformed IPC message: {cause}");
            return;
        }
    };
    if message.kind != "tool_batch" {
        eprintln!("[bridge] ignoring unknown message type '{}'", message.kind);
        return;
    }
    if message.batch_id.is_empty() || message.batch_id.len() > MAX_IDENTIFIER_LEN {
        eprintln!("[bridge] ignoring batch with an invalid batch_id");
        return;
    }
    if message.requests.is_empty() || message.requests.len() > MAX_REQUESTS_PER_BATCH {
        eprintln!(
            "[bridge] ignoring batch with {} requests (allowed: 1..={MAX_REQUESTS_PER_BATCH})",
            message.requests.len()
        );
        return;
    }

    let mut seen_request_ids = HashSet::with_capacity(message.requests.len());
    for request in &message.requests {
        if request.request_id.is_empty() || request.request_id.len() > MAX_IDENTIFIER_LEN {
            eprintln!("[bridge] ignoring batch with an invalid request_id");
            return;
        }
        if request.name.is_empty() || request.name.len() > MAX_IDENTIFIER_LEN {
            eprintln!("[bridge] ignoring batch with an invalid function name");
            return;
        }
        if !seen_request_ids.insert(request.request_id.as_str()) {
            eprintln!(
                "[bridge] ignoring batch with duplicate request_id '{}'",
                request.request_id
            );
            return;
        }
    }

    let tool_names = message
        .requests
        .iter()
        .map(|request| request.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "[bridge] batch {}: {} function call(s) [{}]",
        message.batch_id,
        message.requests.len(),
        tool_names
    );

    let tools = tools.clone();
    let proxy = proxy.clone();
    runtime.spawn(async move {
        let request_count = message.requests.len();
        let batch_id = message.batch_id;
        let mut results_by_index: Vec<Option<Value>> = vec![None; request_count];
        let mut tasks = JoinSet::new();

        for (index, request) in message.requests.into_iter().enumerate() {
            let tools = tools.clone();
            tasks.spawn(async move {
                let ToolCallRequest {
                    request_id,
                    name,
                    arguments,
                } = request;
                // Isolate each tool invocation in its own task. Even if a tool
                // unexpectedly panicked, the outer task still knows which
                // request it belonged to and can return a matching error, so
                // the JavaScript batch can never wait for a missing result.
                let response = match tokio::spawn(
                    async move { tools.execute(&name, arguments).await },
                )
                .await
                {
                    Ok(response) => response,
                    Err(cause) => json!({
                        "ok": false,
                        "error": format!("tool task failed unexpectedly: {cause}"),
                    }),
                };
                (index, request_id, response)
            });
        }

        while let Some(completed) = tasks.join_next().await {
            match completed {
                Ok((index, request_id, response)) => {
                    results_by_index[index] = Some(json!({
                        "request_id": request_id,
                        "response": response,
                    }));
                }
                Err(cause) => eprintln!("[bridge] a tool task failed unexpectedly: {cause}"),
            }
        }

        // Preserve request order; JavaScript maps results by request_id, so
        // parallel completion order never leaks into the response fields.
        let results: Vec<Value> = results_by_index.into_iter().flatten().collect();
        let payload = json!({
            "batch_id": &batch_id,
            "results": results,
        });
        if proxy
            .send_event(UserEvent::DeliverBatch { payload })
            .is_err()
        {
            eprintln!("[bridge] event loop is closed; dropping results for batch {batch_id}");
        }
    });
}

fn delivery_script(payload: &Value) -> Result<String, String> {
    let json = serde_json::to_string(payload).map_err(|cause| cause.to_string())?;
    // U+2028/U+2029 are valid in JSON strings but were historically line
    // terminators in JavaScript. Escaping them keeps the script unambiguous.
    let json = json
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(format!(
        "(function () {{ var bridge = window.__aistudioAgentBridge; if (bridge && typeof bridge.deliver === 'function') {{ bridge.deliver({json}); }} }})();"
    ))
}

fn evaluate_delivery(webview: &wry::WebView, payload: &Value) -> Result<(), String> {
    let script = delivery_script(payload)?;
    webview
        .evaluate_script(&script)
        .map_err(|cause| cause.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_studio_host_is_matched_exactly() {
        assert!(is_ai_studio_host("aistudio.google.com"));
        assert!(is_ai_studio_host("AISTUDIO.GOOGLE.COM."));
        assert!(!is_ai_studio_host("google.com"));
        assert!(!is_ai_studio_host("accounts.google.com"));
        assert!(!is_ai_studio_host("aistudio.google.com.evil.example"));
        assert!(!is_ai_studio_host("evilaistudio.google.com"));
    }

    #[test]
    fn profile_directory_falls_back_when_primary_is_not_usable() {
        let temp = tempfile::tempdir().expect("temp dir");
        let blocked_primary = temp.path().join("profile-is-a-file");
        fs::write(&blocked_primary, b"occupied").expect("write blocker");
        let fallback = temp.path().join("user-data").join("webview_data");

        let chosen = ensure_profile_dir(blocked_primary, Some(fallback.clone()))
            .expect("fallback profile directory");
        assert_eq!(chosen, fallback);
        assert!(chosen.is_dir());
    }

    #[test]
    fn profile_directory_uses_primary_when_available() {
        let temp = tempfile::tempdir().expect("temp dir");
        let primary = temp.path().join("webview_data");
        let fallback = temp.path().join("fallback");

        let chosen =
            ensure_profile_dir(primary.clone(), Some(fallback)).expect("primary profile directory");
        assert_eq!(chosen, primary);
        assert!(chosen.is_dir());
    }

    #[test]
    fn user_agent_is_a_desktop_chrome_user_agent() {
        let user_agent = desktop_chrome_user_agent();
        assert!(user_agent.starts_with("Mozilla/5.0 ("));
        assert!(user_agent.contains("AppleWebKit/537.36"));
        assert!(user_agent.contains(&format!("Chrome/{CHROME_VERSION}")));
        assert!(user_agent.ends_with("Safari/537.36"));
        assert!(!user_agent.contains("Edg/"));
        assert!(!user_agent.contains("wv"));
    }

    #[test]
    fn delivery_script_escapes_js_line_separators() {
        let payload = json!({
            "batch_id": "batch-1",
            "results": [{
                "request_id": "req-1",
                "response": {
                    "ok": true,
                    "content": "line one\u{2028}line two\u{2029}\"quoted\""
                }
            }]
        });
        let script = delivery_script(&payload).expect("build delivery script");
        assert!(script.contains("bridge.deliver("));
        assert!(script.contains("\\u2028"));
        assert!(script.contains("\\u2029"));
        assert!(!script.contains('\u{2028}'));
        assert!(!script.contains('\u{2029}'));
    }
}
