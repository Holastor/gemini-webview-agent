# gemini-webview-agent

A native desktop wrapper, written in Rust, that turns the **Google AI Studio** web chat into an autonomous local coding agent. It embeds AI Studio in a native WebView (`tao` + `wry`), intercepts function-calling cards in the page DOM, executes the requested tools locally in Rust, and submits the results back to the chat automatically.

No browser extension, userscript manager, HTTP proxy, or paid Gemini API key is involved: the agent runs on your normal AI Studio session inside a persistent WebView profile.

> **Host scope:** Google AI Studio lives at **<https://aistudio.google.com/>**, which is the launcher's start URL. For safety, the injected bridge and the Rust IPC handler activate only on that exact HTTPS host. Google sign-in pages and other Google properties do not get access to the local tools. If Google changes the AI Studio URL, update `AI_STUDIO_URL` and `AI_STUDIO_HOST` in `src/main.rs` together with the host check in `src/bridge.js`.

---

## Features

- **Native shell:** `tao` window with one `wry` WebView (WebView2 on Windows, WKWebView on macOS, WebKitGTK on Linux).
- **Persistent Google session:** the WebView profile is stored in `webview_data/` next to the executable, so cookies and sign-in survive restarts. If that directory is not writable, the app falls back to a per-user data directory.
- **Desktop Chrome User-Agent:** a current Chrome UA without WebView/Edge tokens is applied globally.
- **DOM bridge without extensions:** `src/bridge.js` is injected as a `wry` initialization script. It runs only on `https://aistudio.google.com`, polls every 800 ms, and talks to Rust through `window.ipc.postMessage`.
- **Correct batching for parallel function calls:** all unanswered `ms-function-call-chunk` cards with a response input are collected into one batch. A batch is held back while any card's JSON arguments are still streaming. Rust executes the calls in parallel and returns one result set; JavaScript fills every response field with the native input value setter, dispatches `input` and `change`, waits 300 ms, and clicks exactly **one** active Send button (`aria-disabled !== "true"`). This submits one response turn and keeps the conversation state, including `thought_signature`, intact. Transient UI failures are retried without re-running the tools; re-created cards are matched by function name and arguments in DOM order.
- **Workspace sandboxing:** the project root is canonicalized and every file operation is confined to it. Absolute paths, `..` escapes, symlinks, and Windows ambiguous/reserved path components are rejected.
- **Structured, bounded tool results:** every tool returns a JSON object with `ok` and either result fields or `error`. Default reads are capped at 100 KiB, search at 50 matches, command output at 15 KiB per stream, and commands at 60 seconds.
- **Non-blocking UI:** the IPC callback only parses and queues work. File tools run on Tokio's blocking pool; shell commands run asynchronously; results are sent back to the WebView through the `tao` event-loop proxy.

---

## Security warning — read before use

1. **This application executes model-requested code with your user privileges.** `write_file` can overwrite project files and `run_command` can run arbitrary shell commands. There is intentionally **no interactive approval prompt**; the agent runs tool calls automatically. Use it only on projects you own or trust, and keep backups / version control.
2. **Prompt injection is a real risk.** A repository can contain text that tries to make the model run harmful commands or leak files. The bundled system instructions tell the model to treat repository contents as untrusted data, but that is a mitigation, not a guarantee. Do not expose credentials, SSH keys, or unrelated private files to the workspace.
3. **Function calls and their results are visible to Google AI Studio** because they are part of the chat. Local execution is local, but anything read into a function result is sent to the AI Studio conversation. Do not use the agent to read secrets into the chat.
4. **File confinement includes symlink protection.** A symlink, junction that escapes the root, reserved Windows device name, or path traversal attempt is rejected. Hard links and race conditions (a local attacker changing files while a tool runs) are outside this threat model.
5. **Tool IPC is scoped to AI Studio.** The bridge and the Rust IPC validation accept only top-level `https://aistudio.google.com`. Sign-in pages and unrelated Google sites cannot invoke `write_file`/`run_command` through the WebView.
6. **The WebView profile contains your Google cookies.** `webview_data/` is ignored by Git and should never be committed or shared. Run only one instance per profile directory.
7. **Respect Google's terms.** This is a personal local-development workflow wrapper for the AI Studio web UI, not a public API proxy, scraper, or a way to bypass Google authentication or quotas.

---

## Requirements

- **Rust 1.92 or newer** (required by `wry 0.58`). Install via [rustup](https://rustup.rs).
- **Windows 10/11:** Microsoft Edge WebView2 Runtime (normally preinstalled) and the MSVC C++ build tools.
- **macOS:** Xcode Command Line Tools; WKWebView is built in.
- **Linux:** WebKitGTK 4.1 and GTK 3 development packages, for example on Debian/Ubuntu:
  ```bash
  sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev
  ```
  Fedora: `sudo dnf install gcc pkgconf-pkg-config gtk3-devel webkit2gtk4.1-devel`. Arch: `sudo pacman -S base-devel webkit2gtk-4.1`. The Linux build uses `tao`'s GTK container, so both X11 and Wayland are supported.

## Build

```bash
cargo build --release
```

The executable is written to:

- `target/release/aistudio-local-agent.exe` on Windows
- `target/release/aistudio-local-agent` on macOS/Linux

Run the test suite and lints with:

```bash
cargo test
cargo clippy --all-targets -- -D warnings
node --check src/bridge.js
node --test tests/bridge.test.mjs
```

The Node checks require Node.js 18 or newer and have no npm dependencies; they are optional for building the Rust application.

## Usage

```bash
# Use the current directory as the workspace
./target/release/aistudio-local-agent

# Or point it at a specific project
./target/release/aistudio-local-agent /path/to/your/project
```

- The single optional argument is the workspace root. It is canonicalized at startup and must be an existing directory; the default is `.` (the directory from which the launcher was started, not the executable directory).
- `-h` / `--help` prints usage.
- The Google session/profile is stored at `<directory containing the executable>/webview_data/`. If that location cannot be written, a warning is printed and the profile falls back to a per-user data directory (`%LOCALAPPDATA%\aistudio-local-agent\webview_data` on Windows, `~/Library/Application Support/aistudio-local-agent/webview_data` on macOS, or `$XDG_DATA_HOME/aistudio-local-agent/webview_data` / `~/.local/share/aistudio-local-agent/webview_data` on Linux).
- A console window stays attached so `write_file`, `run_command`, and diagnostics can be logged. Lines are prefixed with `[agent]`, `[bridge]`, or `[tool]`.

First launch: sign in to your Google account in the native window, then open Google AI Studio (<https://aistudio.google.com/>). Later launches reuse the saved profile.

---

## Google AI Studio setup

1. Start the launcher and sign in.
2. Open AI Studio and start a chat with a Gemini model that supports function calling.
3. Open the chat's right-hand settings panel, enable **Function calling** (the UI label may be **Tools** in some versions), and paste the contents of [`function_declarations.json`](function_declarations.json).
4. Paste the contents of [`system_instructions.txt`](system_instructions.txt) into **System instructions**.
5. Ask the model to inspect or modify your project, for example:
   > "List the workspace, find the main entry point, and explain how it works. Do not change anything yet."

The bridge only cares about the declarations' names and argument shapes; it does not fetch or validate them from the page. If you change a tool's schema, update both `function_declarations.json` and the Rust handler.

> **Model-side function calling must be enabled in AI Studio.** Without the declarations, the model has no tools to call and the bridge stays idle.

### Included files

| File | Purpose |
| --- | --- |
| `Cargo.toml` | Dependencies and features for Windows, macOS, and Linux. |
| `src/main.rs` | CLI, window/WebView setup, persistent context, IPC validation, Tokio batch dispatch, result delivery. |
| `src/tools.rs` | Sandboxed path handling and all five tools, plus unit tests. |
| `src/bridge.js` | Injected initialization script: DOM observation, batching, filling, single-Send logic. |
| `tests/bridge.test.mjs` | Dependency-free Node DOM harness testing host gating, batching, partial results, response filling, single-Send behavior, retry without re-posting, and re-created/duplicate cards. |
| `function_declarations.json` | Ready-to-paste Google AI Studio function declarations. |
| `system_instructions.txt` | Recommended system instructions for the model. |

---

## Local tools

All paths are relative to the canonical workspace root. Tool results are JSON with an `ok` boolean.

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `list_dir` | `path: string` | Lists one directory. Entries named `.git`, `target`, `build`, and `node_modules` are omitted when listing; naming one explicitly as `path` still inspects it. Directories come first; results are capped at 1,000 entries with a `truncated` flag. |
| `read_file` | `file_path: string`, `start_line?: integer`, `end_line?: integer` | Reads a UTF-8 regular text file. No range means the whole file, except files over 100 KiB are truncated to the first 100 KiB with a `warning` and `returned_bytes`. A range returns 1-based inclusive lines and can read any part of a large file. Binary/NUL data is rejected. |
| `write_file` | `file_path: string`, `content: string` | Creates parent directories and creates/overwrites the complete file. Logs `write_file -> 'path' (N bytes, create/overwrite)` to the console **before** writing. |
| `search_code` | `query: string`, `subpath?: string` | Line-by-line Rust `regex` search. Treats `query` as a regex, so plain substrings work too. Uses the `ignore` crate, respects `.gitignore` (even outside a Git repository), skips hidden files and directories named `.git`, `target`, `build`, `node_modules` during traversal, ignores binary files and files over 10 MiB, and returns at most 50 matches with `path`, 1-based `line`, and `text` (clipped to 500 characters). An excluded directory can still be searched by naming it directly as `subpath`. `limit_reached` is true only when an additional match beyond the 50 returned actually exists. |
| `run_command` | `command: string` | Runs a non-interactive shell command in the workspace root (`cmd.exe /D /S /C` on Windows with the command passed unescaped via `raw_arg`, `sh -c` on Unix) with stdin closed. Timeout is 60 seconds; on timeout the shell and its descendant process tree are terminated. `stdout`/`stderr` keep only their last 15 KiB; flags report truncation. Returns `exit_code`, `stdout`, `stderr`, `timed_out`, `success`, and output truncation flags. A timeout yields `ok: false`, `timed_out: true`, plus captured output; a completed command with a nonzero code has `ok: true, success: false, exit_code: N`. |

Examples of result shapes:

```json
{"ok": true, "file_path": "src/main.rs", "content": "fn main() {}", "truncated": false, "size_bytes": 15,"line_count": 1}
```

```json
{"ok": false, "error": "path escapes the project workspace"}
```

### Path-sandbox details

- Absolute paths and Windows drive/UNC prefixes are rejected.
- `..` components are resolved lexically; popping above the workspace root is rejected.
- Every existing component is checked with `symlink_metadata` and canonicalized; symlinks are refused, and canonical targets must stay under the canonical root.
- `write_file` checks the deepest existing ancestor, requires it to canonicalize inside the root, and appends only the verified missing components.
- On Windows, components containing `:` (alternate data streams), ending in a dot or space, or naming a reserved device (`CON`, `NUL`, `COM1`, `LPT1`, `CONOUT$`, …) are rejected.

---

## Architecture

```text
┌────────────────────────────── Tao event loop (UI thread) ──────────────────────────────┐
│  WindowBuilder ──► tao::Window                                                         │
│  WebContext(Some(<exe>/webview_data))                                                  │
│  WebViewBuilder::new_with_web_context(&mut context)                                    │
│    .with_url("https://aistudio.google.com/")                                           │
│    .with_user_agent(desktop Chrome UA)                                                 │
│    .with_initialization_script(include_str!("bridge.js"))                              │
│    .with_ipc_handler(|req| validate AI Studio origin ─► runtime.spawn(batch))           │
│  Event::UserEvent(DeliverBatch) ──► webview.evaluate_script(bridge.deliver(payload))   │
└────────────────────────────────────────────────────────────────────────────────────────┘
                                      │ window.ipc.postMessage(JSON)
                                      ▼
┌───────────────────────────── Tokio runtime (worker threads) ───────────────────────────┐
│  per batch: JoinSet ─► one async task per call (parallel)                              │
│    list_dir / read_file / write_file / search_code ─► spawn_blocking                   │
│    run_command ─► tokio::process::Command + timeout(60s) + tree kill + tail readers     │
│  collect results by request index ─► EventLoopProxy.send_event(DeliverBatch)            │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

### IPC protocol

The injected script sends one message per pending batch:

```json
{
  "type": "tool_batch",
  "batch_id": "batch-<uuid>",
  "requests": [
    {
      "request_id": "req-<uuid>",
      "name": "read_file",
      "arguments": { "file_path": "Cargo.toml" }
    }
  ]
}
```

Rust evaluates a script that calls `window.__aistudioAgentBridge.deliver(payload)` with:

```json
{
  "batch_id": "batch-<uuid>",
  "results": [
    {
      "request_id": "req-<uuid>",
      "response": { "ok": true, "file_path": "Cargo.toml", "content": "..." }
    }
  ]
}
```

Results are kept in request order, but JavaScript maps them by `request_id`. Requests are accepted only when the IPC source scheme is `https` and the host is exactly `aistudio.google.com`; batches are capped at 256 calls.

### Bridge state machine

1. Every 800 ms, collect cards matching `ms-function-call-chunk` that are not claimed yet and still contain `ms-input-field.function-response-input input`.
2. Read the function name from `.title-text` and arguments from `pre code`. If the name is missing, arguments are empty, or JSON is invalid for **any** pending card, skip the tick and retry later.
3. Assign each call a unique `request_id`, mark the cards as claimed, and post the whole batch to Rust in one IPC message. Polling pauses until the batch completes so cards cannot be double-submitted.
4. On `deliver`, verify that results exist for every request. Resolve the live card nodes (with a guarded fallback if Angular recreates an equivalent card), fill all inputs using:

   ```js
   Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(input, text)
   ```

   and dispatch bubbling `input` and `change` events.
5. Wait 300 ms, then click **one** visible submit button matching `form.input-form button[type="submit"]` whose `aria-disabled` is not `"true"` (and which is not otherwise disabled). If Angular enables it slightly later, retry. Submission failures are retried without re-sending the batch to Rust, so side-effecting tools are never run twice. If Angular recreates card nodes, they are matched by function name and arguments in DOM order (duplicate identical calls are supported). If cards disappear permanently, polling resumes after a short grace period.

DOM selectors are centralized at the top of `src/bridge.js`. Google AI Studio is a live web application and can change its DOM; if cards stop being detected, inspect the page in a debug build (`cargo run`) and update those selectors.

---

## Persistent profile and User-Agent

- `WebContext::new(Some(webview_data_dir))` is passed to `WebViewBuilder::new_with_web_context`. On Windows this sets the WebView2 user data folder; on Linux/macOS it provides persistent website data for the WebKit context.
- The profile directory is created next to the executable (`current_exe().parent()/webview_data`), which keeps multiple builds/working directories from accidentally mixing sessions. The app probes write access there; if the executable lives in a read-only location such as Program Files or `/usr/local/bin`, it logs a warning and falls back to the per-user `aistudio-local-agent/webview_data` directory listed under **Usage**.
- The User-Agent is a desktop Chrome UA with a recent Chrome major version and no `Edg/` or `wv` tokens. **Google controls embedded-browser sign-in policy.** A custom User-Agent plus persistent profile is what this wrapper can legitimately provide; if Google refuses sign-in in an embedded engine, that is an authentication decision this project does not attempt to bypass.

## Troubleshooting

- **"cannot open project directory"** — the argument must exist and be a directory; run with `--help` to check usage.
- **No tools are called** — confirm the page is actually `https://aistudio.google.com` (the bridge is intentionally inactive on other Google hosts), that function declarations are attached in AI Studio's chat settings, and that the model actually emitted a `ms-function-call-chunk` card. Check the console for `[bridge] ...` lines.
- **Cards stop responding** — open the WebView devtools console. The bridge logs `[aistudio-local-agent] Batch ... submit attempt N failed; retrying...` while Angular's Send button or cards are temporarily unavailable. It does not re-run tools during those retries.
- **`refusing to follow symlink`** — pass the real file's path inside the workspace instead of a symlink.
- **A command fails immediately** — commands run in the workspace root with stdin closed and without an interactive shell. Use non-interactive flags (for example `--no-pager`, `-y`), and ensure tools such as `cmake`/`cargo` are on the PATH inherited by the launcher.
- **Output is clipped** — this is intentional: reads cap at 100 KiB by default, search at 50 matches, command streams at their last 15 KiB. Use line ranges, narrower searches, or quieter commands.
- **Non-ASCII command output looks garbled** — command stdout/stderr are decoded as UTF-8 with replacement of invalid byte sequences. Tools that still emit legacy Windows OEM/ANSI code pages may display replacement characters; prefer their UTF-8 output options where available.
- **Viewing debug console** — debug builds have WebView devtools available; right-click → Inspect (or `cargo run` and use the devtools shortcuts) to inspect DOM and console logs.

## License

MIT. See [LICENSE](LICENSE).
