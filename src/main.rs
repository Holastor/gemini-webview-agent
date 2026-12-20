//! Native desktop launcher and coding-agent wrapper for Google AI Studio.
//!
//! The UI thread owns the `tao` window and `wry` WebView. IPC messages arrive
//! synchronously on that thread. Tool batches are handed to Tokio; results and
//! launcher UI updates return through an `EventLoopProxy`, so JavaScript is only
//! evaluated on the thread that owns the WebView. Destructive-action
//! confirmations are rendered inside AI Studio and answered asynchronously over
//! IPC; the native folder picker is the only remaining native dialog.

#![deny(unsafe_code)]

mod config;
mod tools;

use std::{
    collections::{HashMap, HashSet},
    env,
    error::Error,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use config::{Config, CONFIG_FILE_NAME};
use rfd::FileDialog;
use serde::Deserialize;
use serde_json::{json, Value};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{UserAttentionType, WindowBuilder},
};
use tokio::{runtime::Handle, sync::oneshot, task::JoinSet};
use tools::{ConfirmHandler, ConfirmationRequest, Tools};
use wry::{WebContext, WebViewBuilder};

const APP_TITLE: &str = "AI Studio Local Agent";
/// Google AI Studio's application origin. The injected bridge and IPC handler
/// accept exactly this HTTPS host, so other Google properties cannot run local
/// tools through the WebView.
const AI_STUDIO_URL: &str = "https://aistudio.google.com/";
const AI_STUDIO_HOST: &str = "aistudio.google.com";
const BRIDGE_SCRIPT: &str = include_str!("bridge.js");
const LAUNCHER_HTML_TEMPLATE: &str = include_str!("launcher.html");
const LAUNCHER_TOKEN_PLACEHOLDER: &str = "__LAUNCHER_TOKEN__";
const WEBVIEW_DATA_DIR_NAME: &str = "webview_data";
const CHROME_VERSION: &str = "159.0.0.0";
const MAX_REQUESTS_PER_BATCH: usize = 256;
const MAX_IDENTIFIER_LEN: usize = 128;
const BRIDGE_OBJECT: &str = "window.__aistudioAgentBridge";
const LAUNCHER_OBJECT: &str = "window.__launcherAgent";

enum UserEvent {
    DeliverBatch {
        payload: Value,
    },
    EvaluateScript(String),
    OpenAiStudio,
    PickFolder,
    ConfirmRequest {
        request: ConfirmationRequest,
        respond_to: oneshot::Sender<bool>,
    },
    TurnCompleted,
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

#[derive(Debug, Deserialize)]
struct LauncherConfigUpdate {
    confirm_destructive: bool,
    notify_on_complete: bool,
    auto_inject_setup: bool,
    system_instructions: String,
    function_declarations_json: String,
}

#[derive(Debug)]
struct Cli {
    help: bool,
    launcher: bool,
    project: Option<OsString>,
}

struct PendingConfirmation {
    tool_name: String,
    respond_to: oneshot::Sender<bool>,
}

struct AppState {
    config: Config,
    config_path: PathBuf,
    defaults: Config,
    active_tools: Option<Tools>,
    active_workspace: Option<PathBuf>,
    launcher_selected: Option<PathBuf>,
    launcher_token: String,
    tools_executed: bool,
    remembered_confirmations: HashSet<String>,
    pending_confirmations: HashMap<u64, PendingConfirmation>,
    next_confirmation_id: u64,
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
    let cli = parse_cli(env::args_os().skip(1))
        .map_err(|message| format!("{message}\n\nRun with --help to see usage."))?;
    if cli.help {
        print_usage();
        return Ok(());
    }

    let provided_project = match cli.project.as_deref() {
        Some(raw) => Some(canonicalize_project_path(Path::new(raw))?),
        None => None,
    };
    // No arguments (or --launcher) starts on the launcher screen. Supplying a
    // project directory without --launcher preserves the direct-launch workflow.
    let start_in_launcher = cli.launcher || provided_project.is_none();

    let profile_dir = webview_data_dir()?;
    let config_path = profile_dir
        .parent()
        .ok_or("WebView profile directory has no parent directory")?
        .join(CONFIG_FILE_NAME);
    let config_existed = config_path.is_file();
    let mut config = Config::load(&config_path);
    if !config_existed {
        if let Err(cause) = config.save(&config_path) {
            eprintln!(
                "[config] Warning: could not create '{}': {cause}",
                config_path.display()
            );
        }
    }
    if !start_in_launcher {
        if let Some(root) = &provided_project {
            config.record_recent(&display_path(root));
            if let Err(cause) = config.save(&config_path) {
                eprintln!(
                    "[config] Warning: could not save '{}': {cause}",
                    config_path.display()
                );
            }
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("aistudio-agent")
        .enable_all()
        .build()
        .map_err(|cause| format!("failed to create the Tokio runtime: {cause}"))?;
    let runtime_handle = runtime.handle().clone();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let confirm_handler = make_confirm_handler(proxy.clone());
    let loop_proxy = proxy.clone();

    let initial_tools = if start_in_launcher {
        None
    } else {
        provided_project
            .as_ref()
            .map(|root| build_tools(root.clone(), &config, &confirm_handler))
    };
    let launcher_selected = if start_in_launcher {
        provided_project
            .clone()
            .or_else(|| first_existing_recent(&config))
    } else {
        None
    };
    let launcher_token = generate_launcher_token();

    let state = Arc::new(Mutex::new(AppState {
        config,
        config_path,
        defaults: Config::default(),
        active_tools: initial_tools,
        active_workspace: if start_in_launcher {
            None
        } else {
            provided_project.clone()
        },
        launcher_selected,
        launcher_token,
        tools_executed: false,
        remembered_confirmations: HashSet::new(),
        pending_confirmations: HashMap::new(),
        next_confirmation_id: 0,
    }));

    {
        let app = lock_state(&state);
        if let Some(tools) = &app.active_tools {
            println!("[agent] Workspace root: {}", display_path(tools.root()));
            println!("[agent] Start URL: {AI_STUDIO_URL}");
        } else {
            println!("[agent] Start screen: launcher");
        }
        println!("[agent] WebView profile: {}", display_path(&profile_dir));
        println!("[agent] Config file: {}", display_path(&app.config_path));
        if let Some(selected) = &app.launcher_selected {
            println!("[agent] Selected workspace: {}", display_path(selected));
        }
    }
    let user_agent = desktop_chrome_user_agent();
    println!("[agent] User-Agent: {user_agent}");

    let window = WindowBuilder::new()
        .with_title(APP_TITLE)
        .with_inner_size(LogicalSize::new(1440.0, 960.0))
        .with_min_inner_size(LogicalSize::new(900.0, 600.0))
        .build(&event_loop)?;

    let ipc_state = Arc::clone(&state);
    let ipc_proxy = proxy.clone();
    let ipc_runtime = runtime_handle;
    let ipc_confirm_handler = confirm_handler.clone();
    let mut web_context = WebContext::new(Some(profile_dir));
    let builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_user_agent(user_agent)
        .with_initialization_script(BRIDGE_SCRIPT)
        .with_ipc_handler(move |request| {
            let uri = request.uri();
            handle_ipc_message(
                request.body(),
                uri.scheme_str(),
                uri.host(),
                &ipc_state,
                &ipc_proxy,
                &ipc_runtime,
                &ipc_confirm_handler,
            );
        });

    let builder = if start_in_launcher {
        let token = lock_state(&state).launcher_token.clone();
        builder.with_html(render_launcher_html(LAUNCHER_HTML_TEMPLATE, &token))
    } else {
        builder.with_url(AI_STUDIO_URL)
    };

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
        let _keep_state_alive = &state;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                window.request_user_attention(None);
            }
            Event::UserEvent(user_event) => match user_event {
                UserEvent::DeliverBatch { payload } => {
                    if let Err(cause) = evaluate_call(&webview, BRIDGE_OBJECT, "deliver", &payload)
                    {
                        eprintln!("[bridge] failed to deliver tool results: {cause}");
                    }
                }
                UserEvent::EvaluateScript(script) => {
                    if let Err(cause) = webview.evaluate_script(&script) {
                        eprintln!("[ipc] failed to evaluate script: {cause}");
                    }
                }
                UserEvent::OpenAiStudio => {
                    if let Err(cause) = webview.load_url(AI_STUDIO_URL) {
                        eprintln!("[agent] failed to open AI Studio: {cause}");
                    }
                }
                UserEvent::PickFolder => {
                    handle_pick_folder(&state, &loop_proxy);
                }
                UserEvent::ConfirmRequest {
                    request,
                    respond_to,
                } => {
                    handle_confirm_request(&state, &webview, request, respond_to);
                }
                UserEvent::TurnCompleted => {
                    let (had_tools, notify) = {
                        let mut app = lock_state(&state);
                        let had_tools = app.tools_executed;
                        app.tools_executed = false;
                        (had_tools, app.config.notify_on_complete)
                    };
                    let focused = window.is_focused();
                    if had_tools && notify && !focused {
                        window.request_user_attention(Some(UserAttentionType::Informational));
                        println!("[agent] Agent turn completed; requesting user attention");
                    } else {
                        println!(
                            "[agent] Turn completed; notification skipped (had_tools={had_tools}, notify={notify}, focused={focused})"
                        );
                    }
                }
            },
            _ => {}
        }
    });
}

fn print_usage() {
    println!(
        "{APP_TITLE}

USAGE:
    aistudio-local-agent [--launcher] [PROJECT_DIR]

ARGUMENTS:
    PROJECT_DIR    Workspace root for the local tools. With --launcher it is
                   preselected on the launcher screen.

OPTIONS:
    --launcher     Open the launcher screen even if PROJECT_DIR is given.
    -h, --help     Show this help.

With no arguments, the launcher screen opens. Passing PROJECT_DIR without
--launcher opens Google AI Studio directly using that workspace.

The WebView profile and config.json live next to the executable (with a
per-user fallback when that directory is not writable)."
    );
}

fn parse_cli(arguments: impl IntoIterator<Item = OsString>) -> Result<Cli, String> {
    let mut cli = Cli {
        help: false,
        launcher: false,
        project: None,
    };
    for argument in arguments {
        if let Some(text) = argument.to_str() {
            match text {
                "-h" | "--help" => {
                    cli.help = true;
                    continue;
                }
                "--launcher" => {
                    cli.launcher = true;
                    continue;
                }
                _ if text.starts_with('-') => {
                    return Err(format!("unknown option '{text}'"));
                }
                _ => {}
            }
        }
        if cli.project.replace(argument).is_some() {
            return Err("only one PROJECT_DIR argument is allowed".to_owned());
        }
    }
    Ok(cli)
}

fn lock_state(state: &Arc<Mutex<AppState>>) -> MutexGuard<'_, AppState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn make_confirm_handler(proxy: EventLoopProxy<UserEvent>) -> ConfirmHandler {
    let proxy = Arc::new(Mutex::new(proxy));
    Arc::new(move |request| {
        let (sender, receiver) = oneshot::channel();
        let delivered = match proxy.lock() {
            Ok(guard) => guard
                .send_event(UserEvent::ConfirmRequest {
                    request,
                    respond_to: sender,
                })
                .is_ok(),
            Err(_) => false,
        };
        Box::pin(async move {
            if !delivered {
                return false;
            }
            receiver.await.unwrap_or(false)
        })
    })
}

fn handle_confirm_request(
    state: &Arc<Mutex<AppState>>,
    webview: &wry::WebView,
    request: ConfirmationRequest,
    respond_to: oneshot::Sender<bool>,
) {
    let (id, payload) = {
        let mut app = lock_state(state);
        if !app.config.confirm_destructive
            || app.remembered_confirmations.contains(&request.tool_name)
        {
            drop(app);
            if respond_to.send(true).is_err() {
                eprintln!("[agent] confirmation receiver was already closed");
            }
            return;
        }

        app.next_confirmation_id = app.next_confirmation_id.wrapping_add(1);
        if app.next_confirmation_id == 0 {
            app.next_confirmation_id = 1;
        }
        let id = app.next_confirmation_id;
        let tool_name = request.tool_name.clone();
        let payload = json!({
            "id": id,
            "tool_name": request.tool_name,
            "action_badge": request.action_badge,
            "summary": request.summary,
            "details": request.details,
            "diff_preview": request.diff_preview,
        });
        app.pending_confirmations.insert(
            id,
            PendingConfirmation {
                tool_name,
                respond_to,
            },
        );
        (id, payload)
    };

    if let Err(cause) = evaluate_call(webview, BRIDGE_OBJECT, "requestConfirm", &payload) {
        eprintln!("[agent] could not show the in-app confirmation card: {cause}");
        let pending = lock_state(state).pending_confirmations.remove(&id);
        if let Some(pending) = pending {
            let _ = pending.respond_to.send(false);
        }
    }
}

fn handle_confirm_result(value: &Value, state: &Arc<Mutex<AppState>>) {
    let Some(id) = value.get("id").and_then(Value::as_u64) else {
        eprintln!("[bridge] ignoring confirm_result without a numeric id");
        return;
    };
    let allow = value.get("allow").and_then(Value::as_bool).unwrap_or(false);
    let remember = value
        .get("remember")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (pending, first_time_remembered) = {
        let mut app = lock_state(state);
        let Some(pending) = app.pending_confirmations.remove(&id) else {
            eprintln!("[bridge] ignoring confirm_result for unknown confirmation id {id}");
            return;
        };
        let first_time_remembered = allow
            && remember
            && app
                .remembered_confirmations
                .insert(pending.tool_name.clone());
        (pending, first_time_remembered)
    };

    if pending.respond_to.send(allow).is_err() {
        eprintln!("[agent] confirmation receiver for id {id} was already closed");
    }

    if allow && remember {
        println!(
            "[agent] Confirmation approved and '{}' remembered for this session{}",
            pending.tool_name,
            if first_time_remembered {
                ""
            } else {
                " (already remembered)"
            }
        );
    } else if allow {
        println!("[agent] Confirmation approved for '{}'", pending.tool_name);
    } else {
        println!("[agent] Confirmation denied for '{}'", pending.tool_name);
    }
}

fn reset_confirmation_session(app: &mut AppState) {
    app.remembered_confirmations.clear();
    for (_, pending) in app.pending_confirmations.drain() {
        let _ = pending.respond_to.send(false);
    }
}

fn build_tools(root: PathBuf, config: &Config, confirm_handler: &ConfirmHandler) -> Tools {
    if config.confirm_destructive {
        Tools::with_confirmation(root, confirm_handler.clone())
    } else {
        Tools::new(root)
    }
}

fn handle_ipc_message(
    body: &str,
    scheme: Option<&str>,
    host: Option<&str>,
    state: &Arc<Mutex<AppState>>,
    proxy: &EventLoopProxy<UserEvent>,
    runtime: &Handle,
    confirm_handler: &ConfirmHandler,
) {
    let value: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(cause) => {
            eprintln!("[ipc] ignoring malformed message: {cause}");
            return;
        }
    };
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        eprintln!("[ipc] ignoring message without a string type");
        return;
    };

    if kind.starts_with("launcher_") {
        if !launcher_token_matches(state, &value) {
            eprintln!("[launcher] rejected IPC message with an invalid launcher token");
            return;
        }
        handle_launcher_message(kind, &value, state, proxy, confirm_handler);
        return;
    }

    if !is_ai_studio_ipc(scheme, host) {
        eprintln!(
            "[bridge] rejected IPC message from an untrusted origin (scheme={scheme:?}, host={host:?})"
        );
        return;
    }

    match kind {
        "get_config" => handle_get_config(state, proxy),
        "confirm_result" => handle_confirm_result(&value, state),
        "clear_remembered_confirmations" => {
            let mut app = lock_state(state);
            if !app.remembered_confirmations.is_empty() {
                app.remembered_confirmations.clear();
                println!("[agent] Cleared remembered confirmation permissions");
            }
        }
        "turn_completed" => {
            if proxy.send_event(UserEvent::TurnCompleted).is_err() {
                eprintln!("[bridge] event loop is closed; dropping turn_completed");
            }
        }
        "turn_completion_timeout" => {
            eprintln!(
                "[bridge] turn-completion watcher timed out without observing generation; check the Stop/Run button detection in src/bridge.js"
            );
        }
        "tool_batch" => handle_tool_batch(value, state, proxy, runtime),
        other => eprintln!("[bridge] ignoring unknown message type '{other}'"),
    }
}

fn launcher_token_matches(state: &Arc<Mutex<AppState>>, value: &Value) -> bool {
    let expected = lock_state(state).launcher_token.clone();
    value.get("token").and_then(Value::as_str) == Some(expected.as_str())
}

fn handle_get_config(state: &Arc<Mutex<AppState>>, proxy: &EventLoopProxy<UserEvent>) {
    let payload = {
        let app = lock_state(state);
        bridge_config_payload(&app)
    };
    send_script(proxy, BRIDGE_OBJECT, "receiveConfig", &payload);
}

fn bridge_config_payload(app: &AppState) -> Value {
    let config = &app.config;
    let mut remembered = app
        .remembered_confirmations
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    remembered.sort();
    json!({
        "auto_inject_setup": config.auto_inject_setup,
        "system_instructions": config.system_instructions,
        "function_declarations_json": config.function_declarations_json,
        "remembered_confirmations": remembered,
    })
}

fn handle_launcher_message(
    kind: &str,
    value: &Value,
    state: &Arc<Mutex<AppState>>,
    proxy: &EventLoopProxy<UserEvent>,
    confirm_handler: &ConfirmHandler,
) {
    match kind {
        "launcher_get_state" => send_launcher_state(proxy, state),
        "launcher_pick_folder" => {
            if proxy.send_event(UserEvent::PickFolder).is_err() {
                eprintln!("[launcher] event loop is closed; cannot open folder picker");
            }
        }
        "launcher_select_workspace" => {
            let Some(path) = value.get("path").and_then(Value::as_str) else {
                send_launcher_result(
                    proxy,
                    false,
                    "select",
                    "Missing workspace path in launcher request.",
                );
                return;
            };
            match canonicalize_project_path(Path::new(path)) {
                Ok(root) => {
                    lock_state(state).launcher_selected = Some(root);
                    send_launcher_state(proxy, state);
                }
                Err(message) => send_launcher_result(proxy, false, "select", message),
            }
        }
        "launcher_remove_recent" => {
            let Some(path) = value.get("path").and_then(Value::as_str) else {
                send_launcher_result(
                    proxy,
                    false,
                    "remove",
                    "Missing workspace path in launcher request.",
                );
                return;
            };
            let result = {
                let mut app = lock_state(state);
                let mut next_config = app.config.clone();
                if !next_config.remove_recent(path) {
                    Err(format!("'{path}' is not in recent workspaces"))
                } else {
                    let mut next_selected = app.launcher_selected.clone();
                    if next_selected
                        .as_ref()
                        .is_some_and(|selected| display_path(selected) == path)
                    {
                        next_selected = first_existing_recent(&next_config);
                    }
                    next_config.save(&app.config_path).map(|()| {
                        app.config = next_config;
                        app.launcher_selected = next_selected;
                    })
                }
            };
            match result {
                Ok(()) => send_launcher_state(proxy, state),
                Err(message) => send_launcher_result(proxy, false, "remove", message),
            }
        }
        "launcher_save_config" => {
            let update = match parse_launcher_update(value) {
                Ok(update) => update,
                Err(message) => {
                    send_launcher_result(proxy, false, "save", message);
                    return;
                }
            };
            let result = {
                let mut app = lock_state(state);
                let mut next_config = app.config.clone();
                apply_launcher_update(&mut next_config, update);
                match next_config.validate() {
                    Ok(()) => match next_config.save(&app.config_path) {
                        Ok(()) => {
                            app.config = next_config;
                            Ok(())
                        }
                        Err(message) => Err(message),
                    },
                    Err(message) => Err(message),
                }
            };
            match result {
                Ok(()) => send_launcher_result(proxy, true, "save", "Configuration saved."),
                Err(message) => send_launcher_result(proxy, false, "save", message),
            }
        }
        "launcher_launch" => {
            let update = match parse_launcher_update(value) {
                Ok(update) => update,
                Err(message) => {
                    send_launcher_result(proxy, false, "launch", message);
                    return;
                }
            };
            let result = {
                let mut app = lock_state(state);
                match app.launcher_selected.clone() {
                    None => Err("Select a project folder first.".to_owned()),
                    Some(selected) => match canonicalize_project_path(&selected) {
                        Err(message) => Err(format!(
                            "The selected project folder is no longer usable: {message}"
                        )),
                        Ok(root) => {
                            let mut next_config = app.config.clone();
                            apply_launcher_update(&mut next_config, update);
                            match next_config.validate() {
                                Err(message) => Err(message),
                                Ok(()) => {
                                    next_config.record_recent(&display_path(&root));
                                    match next_config.save(&app.config_path) {
                                        Err(message) => Err(message),
                                        Ok(()) => {
                                            let tools = build_tools(
                                                root.clone(),
                                                &next_config,
                                                confirm_handler,
                                            );
                                            reset_confirmation_session(&mut app);
                                            app.config = next_config;
                                            app.active_tools = Some(tools);
                                            app.active_workspace = Some(root.clone());
                                            app.launcher_selected = Some(root);
                                            app.tools_executed = false;
                                            Ok(())
                                        }
                                    }
                                }
                            }
                        }
                    },
                }
            };
            match result {
                Ok(()) => {
                    if proxy.send_event(UserEvent::OpenAiStudio).is_err() {
                        eprintln!("[launcher] event loop is closed; cannot open AI Studio");
                    }
                }
                Err(message) => send_launcher_result(proxy, false, "launch", message),
            }
        }
        other => {
            eprintln!("[launcher] ignoring unknown message type '{other}'");
            send_launcher_result(
                proxy,
                false,
                "unknown",
                format!("Unknown launcher command '{other}'."),
            );
        }
    }
}

fn parse_launcher_update(value: &Value) -> Result<LauncherConfigUpdate, String> {
    serde_json::from_value(value.clone())
        .map_err(|cause| format!("Invalid launcher configuration payload: {cause}"))
}

fn apply_launcher_update(config: &mut Config, update: LauncherConfigUpdate) {
    config.confirm_destructive = update.confirm_destructive;
    config.notify_on_complete = update.notify_on_complete;
    config.auto_inject_setup = update.auto_inject_setup;
    config.system_instructions = update.system_instructions;
    config.function_declarations_json = update.function_declarations_json;
}

fn handle_pick_folder(state: &Arc<Mutex<AppState>>, proxy: &EventLoopProxy<UserEvent>) {
    let picked = FileDialog::new()
        .set_title("Choose project folder")
        .pick_folder();
    let Some(path) = picked else {
        return;
    };
    match canonicalize_project_path(&path) {
        Ok(root) => {
            lock_state(state).launcher_selected = Some(root);
            send_launcher_state(proxy, state);
        }
        Err(message) => send_launcher_result(proxy, false, "select", message),
    }
}

fn launcher_state_payload(app: &AppState) -> Value {
    let config = match serde_json::to_value(&app.config) {
        Ok(value) => value,
        Err(cause) => {
            eprintln!("[launcher] could not serialize config: {cause}");
            Value::Null
        }
    };
    json!({
        "config": config,
        "defaults": {
            "confirm_destructive": app.defaults.confirm_destructive,
            "notify_on_complete": app.defaults.notify_on_complete,
            "auto_inject_setup": app.defaults.auto_inject_setup,
            "system_instructions": app.defaults.system_instructions,
            "function_declarations_json": app.defaults.function_declarations_json,
        },
        "selected_workspace": app.launcher_selected.as_deref().map(display_path),
        "config_path": display_path(&app.config_path),
        "app_version": env!("CARGO_PKG_VERSION"),
    })
}

fn send_launcher_state(proxy: &EventLoopProxy<UserEvent>, state: &Arc<Mutex<AppState>>) {
    let payload = {
        let app = lock_state(state);
        launcher_state_payload(&app)
    };
    send_script(proxy, LAUNCHER_OBJECT, "receiveState", &payload);
}

fn send_launcher_result(
    proxy: &EventLoopProxy<UserEvent>,
    ok: bool,
    action: &str,
    message: impl Into<String>,
) {
    let payload = json!({
        "ok": ok,
        "action": action,
        "message": message.into(),
    });
    send_script(proxy, LAUNCHER_OBJECT, "showResult", &payload);
}

fn send_script(proxy: &EventLoopProxy<UserEvent>, object: &str, method: &str, payload: &Value) {
    match call_method_script(object, method, payload) {
        Ok(script) => {
            if proxy.send_event(UserEvent::EvaluateScript(script)).is_err() {
                eprintln!("[ipc] event loop is closed; dropping script call");
            }
        }
        Err(cause) => eprintln!("[ipc] could not build script for {method}: {cause}"),
    }
}

fn handle_tool_batch(
    value: Value,
    state: &Arc<Mutex<AppState>>,
    proxy: &EventLoopProxy<UserEvent>,
    runtime: &Handle,
) {
    let message: BridgeBatchMessage = match serde_json::from_value(value) {
        Ok(message) => message,
        Err(cause) => {
            eprintln!("[bridge] ignoring malformed tool batch: {cause}");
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

    let tools = {
        let mut app = lock_state(state);
        let Some(tools) = app.active_tools.clone() else {
            eprintln!("[bridge] ignoring tool batch because no workspace is active");
            return;
        };
        app.tools_executed = true;
        tools
    };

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
                // Isolate each tool invocation. Even an unexpected panic keeps
                // its request_id so JavaScript never waits for a missing result.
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

        // Preserve request order; JavaScript maps results by request_id.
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

fn call_method_script(
    object_expression: &str,
    method: &str,
    payload: &Value,
) -> Result<String, String> {
    let json = serde_json::to_string(payload).map_err(|cause| cause.to_string())?;
    // U+2028/U+2029 are valid in JSON strings but were historically line
    // terminators in JavaScript. Escaping them keeps the script unambiguous.
    let json = json
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(format!(
        "(function () {{ var target = {object_expression}; if (target && typeof target.{method} === 'function') {{ target.{method}({json}); }} }})();"
    ))
}

fn evaluate_call(
    webview: &wry::WebView,
    object_expression: &str,
    method: &str,
    payload: &Value,
) -> Result<(), String> {
    let script = call_method_script(object_expression, method, payload)?;
    webview
        .evaluate_script(&script)
        .map_err(|cause| cause.to_string())
}

fn render_launcher_html(template: &str, token: &str) -> String {
    template.replace(LAUNCHER_TOKEN_PLACEHOLDER, token)
}

fn generate_launcher_token() -> String {
    let mut bytes = [0_u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        return bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
    }

    // Extremely unlikely fallback for platforms without OS randomness.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let mut state = nanos ^ (u128::from(std::process::id()) << 64) ^ 0x9e37_79b9_7f4a_7c15;
    let mut token = String::with_capacity(32);
    for _ in 0..32 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        token.push(char::from_digit((state & 0xf) as u32, 16).unwrap_or('0'));
    }
    token
}

fn canonicalize_project_path(path: &Path) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(path).map_err(|cause| {
        format!(
            "Cannot open project directory '{}': {cause}",
            path.display()
        )
    })?;
    let metadata = fs::metadata(&canonical)
        .map_err(|cause| format!("Cannot inspect '{}': {cause}", canonical.display()))?;
    if !metadata.is_dir() {
        return Err(format!("'{}' is not a directory", display_path(&canonical)));
    }
    Ok(canonical)
}

fn first_existing_recent(config: &Config) -> Option<PathBuf> {
    config
        .recent_workspaces
        .iter()
        .find_map(|candidate| canonicalize_project_path(Path::new(candidate)).ok())
}

/// Removes the Windows verbatim prefix so paths shown in the launcher and logs
/// look like ordinary `C:\...` paths. The sandbox always keeps canonical paths.
fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return rest.to_owned();
        }
    }
    text.into_owned()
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

fn is_ai_studio_ipc(scheme: Option<&str>, host: Option<&str>) -> bool {
    scheme == Some("https") && host.is_some_and(is_ai_studio_host)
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
        assert!(is_ai_studio_ipc(Some("https"), Some("aistudio.google.com")));
        assert!(!is_ai_studio_ipc(Some("http"), Some("aistudio.google.com")));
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
    fn method_script_escapes_js_line_separators() {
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
        let script =
            call_method_script(BRIDGE_OBJECT, "deliver", &payload).expect("build delivery script");
        assert!(script.contains("target.deliver("));
        assert!(script.contains("\\u2028"));
        assert!(script.contains("\\u2029"));
        assert!(!script.contains('\u{2028}'));
        assert!(!script.contains('\u{2029}'));

        let config_script = call_method_script(
            BRIDGE_OBJECT,
            "receiveConfig",
            &json!({"auto_inject_setup": true}),
        )
        .expect("build config script");
        assert!(config_script.contains("target.receiveConfig("));

        let launcher_script =
            call_method_script(LAUNCHER_OBJECT, "receiveState", &json!({"ok": true}))
                .expect("build launcher script");
        assert!(launcher_script.contains("target.receiveState("));

        let confirm_script = call_method_script(
            BRIDGE_OBJECT,
            "requestConfirm",
            &json!({
                "id": 1,
                "tool_name": "edit_file",
                "action_badge": "EDIT",
                "summary": "src/main.rs",
                "details": "Replace one occurrence",
                "diff_preview": "@@ -1 +1 @@\n-a\n+b\n"
            }),
        )
        .expect("build confirmation script");
        assert!(confirm_script.contains("target.requestConfirm("));
    }

    #[test]
    fn launcher_token_is_random_hex_and_html_placeholder_is_replaced() {
        let first = generate_launcher_token();
        let second = generate_launcher_token();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(first, second);

        let rendered = render_launcher_html("const token = \"__LAUNCHER_TOKEN__\";", "abc123");
        assert_eq!(rendered, "const token = \"abc123\";");
    }

    #[test]
    fn cli_parsing_distinguishes_direct_and_launcher_modes() {
        let no_args = parse_cli(Vec::<OsString>::new()).expect("parse empty CLI");
        assert!(!no_args.launcher);
        assert!(no_args.project.is_none());

        let launcher = parse_cli([OsString::from("--launcher")]).expect("parse launcher flag");
        assert!(launcher.launcher);
        assert!(launcher.project.is_none());

        let project = parse_cli([OsString::from("some/project")]).expect("parse project path");
        assert!(!project.launcher);
        assert_eq!(project.project, Some(OsString::from("some/project")));

        let both = parse_cli([OsString::from("--launcher"), OsString::from("some/project")])
            .expect("parse launcher plus project");
        assert!(both.launcher);
        assert_eq!(both.project, Some(OsString::from("some/project")));

        assert!(parse_cli([OsString::from("--unknown")]).is_err());
        assert!(parse_cli([OsString::from("one"), OsString::from("two")]).is_err());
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
}
