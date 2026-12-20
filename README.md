# gemini-webview-agent

[![CI](https://github.com/Holastor/gemini-webview-agent/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Holastor/gemini-webview-agent/actions/workflows/ci.yml)

A native desktop launcher and coding-agent wrapper for **Google AI Studio**, written in Rust. It embeds AI Studio in a native WebView (`tao` + `wry`), injects the agent's system instructions and function declarations into new chats, intercepts function-calling cards in the page DOM, executes the requested tools locally, and submits the results back to the chat automatically.

No browser extension, userscript manager, HTTP proxy, or paid Gemini API key is needed: the agent runs on your normal AI Studio session inside a persistent WebView profile.

> **Host scope:** Google AI Studio lives at **<https://aistudio.google.com/>**, which is the launcher's start URL. For safety, the injected bridge and the Rust IPC handler accept only that exact HTTPS host. Google sign-in pages and other Google properties do not get access to local tools.

---

## Features

- **Launcher and configuration editor:** with no CLI arguments (or `--launcher`), a dark start screen opens with a native folder picker, recent workspaces, behavior toggles, and tabbed editors for System instructions and Function Declarations (JSON). Settings persist in `config.json` next to `webview_data`.
- **Automatic AI Studio setup:** on a new empty chat, the bridge fetches the current configuration through IPC and fills the System instructions field, enables Function calling, opens the declarations editor, inserts the JSON, and saves the dialog.
- **Manual re-apply:** a small floating **Re-apply AI setup** button and the `Ctrl+Shift+I` shortcut reapply both settings in any chat when Google changes the layout or after a **New Chat** click.
- **Nine local tools:** `list_dir`, `read_file`, `write_file`, `search_code`, `run_command`, `edit_file`, `git_diff`, `get_outline`, and `manage_file`.
- **In-app confirmation cards:** when `confirm_destructive` is enabled, `write_file`, `edit_file`, `manage_file`, `git_diff(revert=true)`, and `run_command` pause for a dark card above the prompt composer. The card shows the action badge, tool name, path or command, a compact unified diff for writes/edits, and **Confirm** / **Deny** / **Remember for this session** controls. Parallel calls queue one at a time; remembered permissions can be reset from the control next to **Re-apply AI setup**.
- **Completion notifications:** after a tool-using turn finishes while the window is in the background, the app requests attention in the taskbar/dock.
- **Correct batching for parallel function calls:** all unanswered `ms-function-call-chunk` cards with a response input are collected into one batch. A batch is held back while arguments JSON is streaming. Rust executes calls in parallel; JavaScript fills every response field with the native setter, dispatches `input`/`change`, waits 300 ms, and clicks **one** active Send button. This preserves one response turn and the conversation's `thought_signature`.
- **Resilient submission:** transient UI failures are retried without re-sending the batch to Rust, so side-effecting tools are never executed twice. Re-created Angular cards (including duplicate identical calls) are recovered in DOM order.
- **Workspace sandboxing:** every path is resolved against the canonical project root. Absolute paths, `..` escapes, symlinks, and Windows ambiguous/reserved path components are rejected.
- **Structured, bounded results:** reads default to 100 KiB, search to 50 matches, command output to the last 15 KiB per stream, Git output to the last 20 KiB per stream, and `get_outline` to 200 declarations.
- **Persistent Google session:** WebView data lives in `webview_data/` beside the executable, with a per-user fallback if that directory is not writable.

---

## Security warning

1. **This application executes model-requested code with your user privileges.** `write_file`, `edit_file`, `manage_file`, and `run_command` can modify files or execute arbitrary commands. The in-app confirmation card is enabled by default, but you can disable it in the launcher. Use the agent only on projects you trust and keep backups/version control.
2. **Prompt injection is a real risk.** A repository can contain text that tries to make the model run harmful commands or leak files. The bundled system instructions tell the model to treat repository content as untrusted data, but that is a mitigation, not a guarantee. Do not expose credentials or unrelated private files to the workspace.
3. **Tool arguments and results are part of the AI Studio chat.** Local execution is local, but anything read into a function result is sent to Google's conversation. Do not use the agent to read secrets into the chat.
4. **File confinement includes symlink protection.** Symlinks, junctions that escape the root, reserved Windows device names, and traversal are rejected. Hard links and local race conditions are outside this threat model.
5. **Auto-injection modifies AI Studio chat settings.** The app fills System instructions and Function declarations automatically into a new empty chat when `auto_inject_setup` is enabled. Review the generated prompt and declarations before relying on them.
6. **Tool IPC is scoped to AI Studio.** The bridge and Rust IPC validation accept only top-level `https://aistudio.google.com`; launcher commands additionally require a per-process random token embedded in the launcher HTML. Sign-in pages and other Google sites cannot invoke local tools.
7. **The WebView profile contains your Google cookies.** `webview_data/`, `config.json`, and logs are ignored by Git and should never be committed or shared. Run only one instance per profile directory.
8. **Respect Google's terms.** This is a personal local-development wrapper for the AI Studio web UI, not a public API proxy, scraper, or a way to bypass Google authentication or quotas.

---

## Requirements

- **Rust 1.92 or newer** (required by `wry 0.58` and `rfd 0.18`). Install via [rustup](https://rustup.rs).
- **Windows 10/11:** Microsoft Edge WebView2 Runtime (normally preinstalled) and the MSVC C++ build tools.
- **macOS:** Xcode Command Line Tools; WKWebView is built in.
- **Linux:** WebKitGTK 4.1, GTK 3, and the XDG desktop portal development files used by `rfd`:
  ```bash
  sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev libwayland-dev libxkbcommon-dev
  ```
  Fedora: `sudo dnf install gcc pkgconf-pkg-config gtk3-devel webkit2gtk4.1-devel wayland-devel libxkbcommon-devel`. Arch: `sudo pacman -S base-devel webkit2gtk-4.1`. The Linux build uses `tao`'s GTK container, supporting X11 and Wayland.
- **Node.js 18+** only for the optional bridge JavaScript tests; no npm dependencies are required.

## Build and test

```bash
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
node --check src/bridge.js
node --test tests/bridge.test.mjs
```

The release binary is written to `target/release/aistudio-local-agent.exe` on Windows or `target/release/aistudio-local-agent` on macOS/Linux.

### Build scripts

Local build helpers are included in the repository root:

| Script | Platform | Purpose |
| --- | --- | --- |
| [`build.ps1`](build.ps1) | Windows (PowerShell 5.1+ / PowerShell 7), also usable on Unix with `pwsh` | Builds, optionally runs Rust checks, and copies the executable to `dist/`. |
| [`build.bat`](build.bat) | Windows cmd / double-click | Prefers `pwsh`, falls back to Windows PowerShell, and forwards all options to `build.ps1`. |
| [`build.sh`](build.sh) | Linux / macOS | Bash equivalent of `build.ps1`. |

```powershell
# Windows PowerShell
.\build.ps1                  # Release build
.\build.ps1 -All             # fmt check + Clippy + Rust tests + Release build
.\build.ps1 -Configuration Debug -Tests
.\build.ps1 -Clean -Run

# cmd / double-click
build.bat
build.bat -All
```

```bash
# Linux / macOS
chmod +x build.sh
./build.sh                   # Release build
./build.sh --all             # fmt check + Clippy + Rust tests + Release build
./build.sh --debug --tests
./build.sh --run
```

- **Release artifact:** `dist/aistudio-local-agent.exe` on Windows or `dist/aistudio-local-agent` on Unix.
- **Debug artifact:** `dist/debug/aistudio-local-agent.exe` or `dist/debug/aistudio-local-agent` (debug builds never overwrite the release artifact).
- `-All` / `--all` runs `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`, then the selected build. The bridge JavaScript tests are separate (`node --test tests/bridge.test.mjs`) and are run by CI.
- `-Run` / `--run` starts the copied executable after a successful build.
- The scripts do not install Rust, system libraries, or WebView2; see **Requirements** above. `dist/` is ignored by Git.
- If PowerShell refuses to run `.ps1` files under the default execution policy, use `build.bat` or run `powershell -ExecutionPolicy Bypass -File .\build.ps1`.

### Project layout

| File | Purpose |
| --- | --- |
| `Cargo.toml` | Crate dependencies and Tokio features. |
| `src/main.rs` | CLI, launcher/WebView flow, config state, IPC routing, native dialogs, notifications, Tokio batch dispatch. |
| `src/tools.rs` | Nine workspace tools, path sandboxing, confirmation hooks, Git integration, outline parser, and Rust unit tests. |
| `src/config.rs` | `config.json` persistence, defaults, recent-workspace normalization, declarations validation, and unit tests. |
| `src/launcher.html` | Embedded dark launcher UI (HTML/CSS/JS). |
| `src/bridge.js` | AI Studio DOM bridge: batching, setup auto-injection, re-apply UI, turn completion. |
| `tests/bridge.test.mjs` | Dependency-free Node DOM harness for the bridge. |
| `function_declarations.json` / `system_instructions.txt` | Defaults compiled into the app via `config.rs`. |
| `build.ps1`, `build.bat`, `build.sh` | Local build scripts that place final executables in `dist/`. |
| `.github/workflows/ci.yml` | Cross-platform CI (fmt, Clippy, Rust tests, bridge JavaScript tests). |

## Usage

```bash
# Open the launcher screen (default when no arguments are given)
./target/release/aistudio-local-agent

# Open the launcher even if a project path is supplied (it is preselected)
./target/release/aistudio-local-agent --launcher /path/to/your/project

# Direct-launch AI Studio with a workspace, skipping the launcher
./target/release/aistudio-local-agent /path/to/your/project

# Show help
./target/release/aistudio-local-agent --help
```

- With **no arguments** (or with `--launcher`) the start screen opens. Pick a project folder using the native dialog or click a recent project.
- Supplying a **project path without `--launcher`** keeps the direct workflow: AI Studio opens immediately and the path is added to recent workspaces.
- The launcher's **Re-apply AI setup** button and `Ctrl+Shift+I` work inside AI Studio as well. Use `--launcher` when you need to change settings again after relaunching.

### Launcher screen

- **Project folder:** native `rfd::FileDialog::pick_folder()` plus a clickable recent-workspace list (up to 10 entries, newest first) with per-entry removal.
- **Agent behavior toggles:** `confirm_destructive`, `notify_on_complete`, `auto_inject_setup`.
- **System Instructions** and **Function Declarations (JSON)** are edited in tabbed textareas. JSON is validated live and again by Rust before saving or launching.
- **Reset to Defaults** buttons restore each editor independently; **Reset Everything** also restores the three toggles in the editor.
- **Save Settings** validates and persists without leaving the screen. **Launch AI Studio** saves, activates the workspace/tools, and navigates the WebView to AI Studio. `Ctrl/Cmd+Enter` saves.
- The footer shows the active `config.json` path and app version.

### Files on disk

- `webview_data/` is created next to the executable and holds the Google session.
- `config.json` sits beside `webview_data/`. On a machine where the executable directory is not writable, both fall back to a per-user directory:
  - Windows: `%LOCALAPPDATA%\aistudio-local-agent\`
  - macOS: `~/Library/Application Support/aistudio-local-agent/`
  - Linux: `$XDG_DATA_HOME/aistudio-local-agent/` or `~/.local/share/aistudio-local-agent/`

The config file has this shape:

```json
{
  "recent_workspaces": ["C:/path/to/project"],
  "confirm_destructive": true,
  "notify_on_complete": true,
  "auto_inject_setup": true,
  "system_instructions": "...",
  "function_declarations_json": "[ ... ]"
}
```

`system_instructions` and `function_declarations_json` are prefilled from [`system_instructions.txt`](system_instructions.txt) and [`function_declarations.json`](function_declarations.json). Missing fields fall back to defaults; a corrupt `config.json` logs a warning and loads defaults. Only up to 10 recent workspaces are retained.

---

## Automatic AI Studio setup

When the AI Studio page loads, the injected bridge posts `{"type":"get_config"}`. Rust answers through `window.__aistudioAgentBridge.receiveConfig(...)` with:

```json
{
  "auto_inject_setup": true,
  "system_instructions": "...",
  "function_declarations_json": "[ ... ]"
}
```

When `auto_inject_setup` is true and the page is a **new, empty chat** (path containing `/prompts/new_chat` and/or an `Untitled prompt` title, with no chat turns and an empty prompt box), the bridge:

1. Opens the **System instructions** editor. Current AI Studio shows a `button.system-instructions-card`; clicking it opens a `mat-dialog-container` with `textarea[aria-label="System instructions"]`. The bridge focuses that textarea, writes the prompt through the native `HTMLTextAreaElement.prototype.value` setter, dispatches bubbling `input` and `change` events, then clicks the dialog's **Close panel** button (the editor auto-saves through Angular). Fallback paths still handle a directly visible textarea, a label-based location, or an expandable section.
2. Finds the **Function calling** container, switches its `role="switch"` toggle on if needed, clicks **Edit** (`.edit-function-declarations-button`), waits for the editor dialog, selects the **Code Editor** tab if present, writes the declarations JSON through the native setter with `input`/`change`, and clicks **Save** in the dialog.
3. Marks the empty-chat injection complete. A click on **New chat**, a transition out of and back into an empty chat, or a new config message resets that state.

The bridge always adds a low-opacity floating **Re-apply AI setup** button and handles `Ctrl+Shift+I` (or `Cmd+Shift+I`) to repeat the same procedure manually, regardless of the auto-inject flag. All failure paths log to the WebView console with the `[aistudio-local-agent]` prefix.

**Selector caveat:** Google AI Studio is a live Angular application and its DOM can change. The function-calling selectors are based on stable hooks (`[data-test-id="functionCallingTooltip"]`, `.edit-function-declarations-button`, `button[aria-label="Save the current function declarations"]`, `ms-edit-function-declarations-dialog`, textareas). System instructions are discovered through the card button (`button.system-instructions-card`), the `textarea[aria-label*="system instruction" i]` selector, and label/aria heuristics. If the right settings panel is closed, the bridge tries known "run settings" toggles but otherwise leaves the UI untouched; open the panel and use the floating button. Selectors are centralized near the top of [`src/bridge.js`](src/bridge.js) for easy updates.

### Completion notifications

After the bridge submits a tool-response turn it watches the page for generation activity: Stop controls/spinner selectors and the composer button whose `.run-button-label` changes from `Run` to `Stop`. A `MutationObserver` records that transition as well, so a minimized WebView's throttled timers cannot cause the busy state to be missed. After 800 ms of idle time with no new tool cards, the bridge posts `{"type":"turn_completed"}` to Rust. Rust requests taskbar/dock attention only if:

- at least one tool batch was executed for this turn, and
- `notify_on_complete` is enabled, and
- the window is not focused.

Focusing the window clears the attention request. If AI Studio changes its Stop/generating indicators, the watcher logs a timeout and does not send a notification; tool handling is unaffected.

---

## Google AI Studio setup

With `auto_inject_setup` enabled, launching AI Studio and opening a **new empty chat** should populate System instructions and Function declarations automatically. If the UI changes or auto-injection reports missing fields, you can still paste them manually:

1. Open the chat's right-hand settings panel and enable **Function calling** (labelled **Tools** in some versions).
2. Paste [`function_declarations.json`](function_declarations.json) into the declarations editor.
3. Paste [`system_instructions.txt`](system_instructions.txt) into **System instructions**.
4. Or press the floating **Re-apply AI setup** button / `Ctrl+Shift+I` after fixing the panel state.

Function declarations must be a JSON array of objects with unique non-empty `name` strings; Rust and the launcher enforce this before saving or injecting.

---

## Local tools

All paths are relative to the canonical workspace root. Results are JSON objects with an `ok` boolean. Unless noted, destructive tools are confirmed when `confirm_destructive` is true.

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `list_dir` | `path: string` | Lists one directory, omitting entries named `.git`, `target`, `build`, and `node_modules` (an excluded directory can still be named explicitly). Directories first; capped at 1,000 entries. |
| `get_outline` | `file_path: string` | Returns a fast structural map for Rust, C/C++, Python, and JS/TS source: types, functions, and methods with 1-based line numbers and signatures, up to 200 entries (`truncated` reports more). Includes `class`, `struct`, `enum`, `union`, `namespace`, `trait`, `impl`, `fn`, `def`, `function`, `inline`, template lines, and top-level signatures. |
| `search_code` | `query: string`, `subpath?: string` | Line-by-line Rust `regex` search respecting `.gitignore`. Skips hidden files and, during traversal, `.git`, `target`, `build`, `node_modules`; ignores binary files and files over 10 MiB. Returns at most 50 matches with `path`, 1-based `line`, and `text` (clipped to 500 chars). `limit_reached` is true only if an additional match exists. An excluded directory can be searched by naming it as `subpath`. |
| `read_file` | `file_path: string`, `start_line?: integer`, `end_line?: integer` | Reads a UTF-8 regular file. Without a range, files over 100 KiB are truncated to at most 100 KiB with a warning. Ranges are 1-based inclusive. Binary/NUL data is rejected. |
| `write_file` | `file_path: string`, `content: string` | Creates parent directories and creates/overwrites a complete file. Logs `write_file -> 'path' ...` before writing. **Confirmed.** |
| `edit_file` | `file_path: string`, `old_text: string`, `new_text: string` | Replaces exactly one occurrence in an existing UTF-8 file. Errors: `"old_text not found in file"` for zero matches and `"old_text matched multiple times; include more surrounding context lines to make it unique"` for several. Empty `old_text` is rejected. **Confirmed.** |
| `manage_file` | `action: string`, `source_path: string`, `dest_path?: string` | `delete` removes a file or empty directory. `move` renames/moves files or directories, requires `dest_path`, creates missing parent directories, and refuses existing destinations or moving a directory into itself. **Confirmed.** |
| `git_diff` | `file_path?: string`, `revert?: boolean` | Without `revert=true`, runs `git status --short` and `git diff` (or `git diff -- <file_path>`) in the workspace, returning each stream tail-capped at 20 KiB. With `revert=true`, `file_path` is required and `git checkout -- <file_path>` discards uncommitted changes. **Confirmed when reverting.** |
| `run_command` | `command: string` | Runs a non-interactive shell command in the root (`cmd.exe /D /S /C` on Windows via `raw_arg`, `sh -c` on Unix) with stdin closed. **Confirmed.** Timeout is 60 seconds; the shell's process tree is terminated on timeout. `stdout`/`stderr` keep their last 15 KiB with truncation flags. Returns `exit_code`, `stdout`, `stderr`, `timed_out`, `success`, and truncation flags. A nonzero exit has `ok: true, success: false`; a timeout yields `ok: false, timed_out: true` plus captured output. |

### Confirmation flow

When `confirm_destructive` is enabled, a destructive tool builds a structured confirmation request before touching the workspace:

```json
{
  "id": 1,
  "tool_name": "edit_file",
  "action_badge": "EDIT",
  "summary": "src/main.rs",
  "details": "Replace one occurrence in 'src/main.rs' (17 character(s) -> 21 character(s)).",
  "diff_preview": "@@ -10,7 +10,7 @@\n ...\n"
}
```

- `write_file` and `edit_file` include `diff_preview`. Existing files use a line-based unified diff (`similar`, 3 lines of context); a new file shows its first 30 added lines with `+` prefixes. Large previews are compacted to 160 lines / 12 KiB, lines are clipped at 500 characters, and the preview ends with `... truncated ...` when clipped. `edit_file` validates its old-text match before asking, so invalid edits fail without a confirmation.
- `manage_file` uses `DELETE` or `MOVE`, `git_diff(revert=true)` uses `REVERT`, and `run_command` uses `SHELL`; these requests have `summary`, `details`, and no diff preview.

Rust's event loop checks `confirm_destructive` and the in-memory remembered-tool set. If the tool is not remembered, it sends the request to `window.__aistudioAgentBridge.requestConfirm(...)` and awaits a `oneshot` channel. The bridge serializes the queue and shows **one** card at a time directly above the `ms-prompt-box` composer (falling back to a fixed bottom-center card above the prompt when no composer is found).

The card uses the AI Studio dark palette (`#1e1f20` background, `#333537` border, 12 px radius), a copy button for the path/command, a scrollable monospace diff (`max-height: 220px`, deleted lines red, added lines green, `@@` hunk headers muted blue), the note `Write/shell actions modify your local workspace.`, and:

- **Confirm** — approves the call; **Enter** also confirms unless focus is in the main chat prompt.
- **Deny** — rejects the call with `{ "ok": false, "error": "Action denied by the user" }`; **Escape** also denies.
- **Remember for this session** — after **Confirm**, remembers the tool by `tool_name` for this window/session. Queued calls for the same tool are auto-approved immediately, and future calls skip the card.

Remembered permissions are never written to `config.json`. They live in the bridge and in `AppState` only, are restored into the card UI through `get_config` after a page reload, are cleared when a new workspace is launched, and disappear when the window closes. A compact **Reset remembered (N)** button appears above **Re-apply AI setup** only while at least one tool is remembered; clicking it clears both the bridge and Rust state.

### Sandbox details

- Absolute paths and Windows drive/UNC prefixes are rejected.
- `..` is normalized; escaping above the root is rejected.
- Existing components are checked with `symlink_metadata` and canonicalized; symlinks are refused and canonical targets must stay under the root.
- New paths require the deepest existing ancestor to canonicalize inside the root; missing components are appended and parent directories are created only after validation.
- Windows components containing `:`, ending in a dot or space, or naming reserved devices (`CON`, `NUL`, `COM1`, `LPT1`, `CONOUT$`, …) are rejected.
- `git_diff` uses `git` directly with an argument vector and a validated relative pathspec; `run_command` is the only shell-invoking tool.

---

## Architecture

```text
┌──────────────────────────── Tao event loop (UI thread) ─────────────────────────────┐
│  Launcher HTML (with_html) ──IPC(token)──┐                                          │
│    get_state / pick_folder / select /    │                                          │
│    remove_recent / save_config / launch  │                                          │
│                                          ▼                                          │
│  AppState { config, active_tools, launcher_selected, tools_executed,                │
│              remembered_confirmations, pending_confirmations, ... }                 │
│  rfd FileDialog ◄── PickFolder event                                                │
│  requestConfirm ──EvaluateScript──► bridge (id, badge, summary, details, diff)       │
│  confirm_result / clear_remembered_confirmations ◄──IPC── resolve oneshots/state    │
│  window.request_user_attention ◄── TurnCompleted event                              │
│                                                                                     │
│  AI Studio WebView (aistudio.google.com)                                            │
│    bridge.js ──IPC: get_config / tool_batch / turn_completed / confirm_result       │
│    receiveConfig / requestConfirm / deliver(payload) ◄── EvaluateScript             │
│    inline confirmation card queue + session remembered tools + reset control         │
└─────────────────────────────────────────────────────────────────────────────────────┘
                                      │ tool_batch
                                      ▼
┌──────────────────────────── Tokio runtime (worker threads) ────────────────────────┐
│  per batch: JoinSet ─► one task per call (parallel)                                 │
│    file/search/outline/edit/manage/git_diff/run_command tools                        │
│    run_command: direct spawn, 60 s timeout, process-tree termination, tail capture   │
│    tools may await a UI confirmation oneshot before destructive actions              │
│  results by request index ─► EventLoopProxy.send_event(DeliverBatch)                 │
└─────────────────────────────────────────────────────────────────────────────────────┘
```

### IPC protocol

Launcher messages are JSON objects containing `type`, the per-process launcher `token`, and command-specific fields (`launcher_get_state`, `launcher_pick_folder`, `launcher_select_workspace`, `launcher_remove_recent`, `launcher_save_config`, `launcher_launch`). Rust answers with `window.__launcherAgent.receiveState(...)` or `window.__launcherAgent.showResult(...)`.

AI Studio messages use the exact HTTPS origin policy:

```json
{
  "type": "tool_batch",
  "batch_id": "batch-<uuid>",
  "requests": [
    {
      "request_id": "req-<uuid>",
      "name": "edit_file",
      "arguments": { "file_path": "src/main.rs", "old_text": "...", "new_text": "..." }
    }
  ]
}
```

Rust evaluates `window.__aistudioAgentBridge.deliver(payload)`:

```json
{
  "batch_id": "batch-<uuid>",
  "results": [
    {
      "request_id": "req-<uuid>",
      "response": { "ok": true, "file_path": "src/main.rs", "replacements": 1 }
    }
  ]
}
```

`{"type":"get_config"}` triggers `receiveConfig(...)` and includes the current `remembered_confirmations` array. `{"type":"turn_completed"}` triggers the optional attention request. Batches are capped at 256 calls; every request gets a unique `request_id`. Origin checks require `https` and host exactly `aistudio.google.com`.

For a confirmation, Rust calls:

```js
window.__aistudioAgentBridge.requestConfirm({
  id: 7,
  tool_name: "edit_file",
  action_badge: "EDIT",
  summary: "README.md",
  details: "Replace one occurrence in 'README.md' (17 character(s) -> 21 character(s)).",
  diff_preview: "@@ -1,3 +1,3 @@\n ...\n"
});
```

The card posts back:

```json
{ "type": "confirm_result", "id": 7, "allow": true, "remember": true }
```

`allow: false` resolves the tool's confirmation as denied with a structured tool error. `remember: true` with `allow: true` adds the `tool_name` to the session permission set. The reset control posts `{"type":"clear_remembered_confirmations"}`. These messages are accepted only from `https://aistudio.google.com`; the launcher token rule still applies to launcher messages.

### Bridge state machine

1. Every 800 ms, request config if it has not arrived yet, run auto-injection if configured, then collect unclaimed `ms-function-call-chunk` cards that still contain `ms-input-field.function-response-input input`.
2. Wait while any pending card's title/arguments are missing or JSON is incomplete; dispatch all pending cards as one batch and pause polling until submission completes.
3. On `deliver`, verify all request IDs are present. Resolve live cards (including re-created/duplicate cards in DOM order), fill every field using the native `HTMLInputElement.prototype.value` setter and bubbling `input`/`change` events.
4. Wait 300 ms and click exactly one visible active `form.input-form button[type="submit"]` with `aria-disabled !== "true"`. Retry transient UI failures without re-sending tool requests to Rust. If cards disappear for 5 seconds, give up and resume polling.
5. After successful Send, arm the `turn_completed` watcher.

---

## Persistent profile and User-Agent

- `WebContext::new(Some(profile_dir))` is passed to `WebViewBuilder::new_with_web_context`. On Windows this sets the WebView2 user data folder; on Linux/macOS it provides persistent website data for the WebKit context.
- The profile lives next to the executable (`webview_data/`, or the per-user fallback). The app probes write access by creating and removing a tiny hidden file in that directory before choosing it.
- The User-Agent is a desktop Chrome UA without `Edg/` or `wv` tokens. **Google controls embedded-browser sign-in policy.** A custom User-Agent plus persistent profile is what this wrapper can legitimately provide; if Google refuses sign-in in an embedded engine, that is an authentication decision this project does not attempt to bypass.

## Troubleshooting

- **No tools are called** — confirm the page is actually `https://aistudio.google.com` (the bridge is inactive on other Google hosts), function declarations are present, and the model emitted a function-call card. Check the app console for `[bridge]` lines.
- **Auto-injection logs missing fields** — open AI Studio's right-hand run-settings panel so the System instructions and Function calling controls are rendered, then press **Re-apply AI setup** or `Ctrl+Shift+I` and inspect the WebView console (`cargo run` is a debug build with devtools available). Google may have renamed a control; update the selectors near the top of `src/bridge.js`.
- **A confirmation card appears for every tool call** — expected with `confirm_destructive` enabled. Check **Remember for this session** and confirm a tool to auto-approve later calls of that tool, or use **Reset remembered (N)** to clear saved permissions. Turn the setting off in the launcher if you are working in a disposable workspace.
- **Confirmation card does not appear** — confirm the page is AI Studio, not a sign-in or error page, and check the WebView console for `[aistudio-local-agent]` errors. If `ms-prompt-box` is absent the card falls back to a fixed block above the prompt. Rust logs the request/result as `[agent] Confirmation ...`.
- **No taskbar/dock notification** — notifications only fire after a tool-using turn, when the window is unfocused and `notify_on_complete` is enabled. Check the app console: `[agent] Turn completed; notification skipped (had_tools=…, notify=…, focused=…)` explains a skipped notification, while `[bridge] turn-completion watcher timed out without observing generation` means Google changed the Stop/Run button UI.
- **"cannot open project directory"** — the argument must exist and be a directory; `--help` shows usage.
- **`refusing to follow symlink`** — pass the real file's path inside the workspace.
- **A command fails immediately** — commands run in the workspace root with stdin closed and no interactive shell. Use non-interactive flags (`--no-pager`, `-y`, …) and ensure tools such as `cmake`/`cargo` are on PATH.
- **Output is clipped** — intentional limits: read 100 KiB by default, search 50 matches, command streams 15 KiB, Git outputs 20 KiB, outline 200 entries. Use narrower paths/ranges or quieter commands.
- **Non-ASCII command output looks garbled** — stdout/stderr are decoded as UTF-8 with lossy replacement. Legacy Windows OEM/ANSI tools may show replacement characters; prefer their UTF-8 output options.
- **Config does not save next to the exe** — the executable directory wasn't writable; check the `[config]` warning / launcher footer for the per-user fallback path.

## License

MIT. See [LICENSE](LICENSE).
