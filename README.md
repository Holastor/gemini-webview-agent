# gemini-webview-agent

A lightweight native desktop wrapper written in Rust that turns the **Google AI Studio** web interface into an autonomous local coding agent.

It embeds Google AI Studio inside a native `WebView` (`tao` + `wry`), intercepts `Function Calling` cards directly from the DOM, executes the requested operations natively on your machine, and automatically submits the results back into the chat.

## Key Features

* **Zero Browser Extensions:** Injects the DOM bridge natively via `WebView` initialization scripts and communicates over an in-memory IPC channel (`window.ipc.postMessage`) — no Tampermonkey or local HTTP proxy needed.
* **Persistent Session:** Stores browser profile data locally in `./webview_data` so your Google login persists across restarts.
* **Parallel Tool Execution:** Batches simultaneous function calls, waits for all of them to finish, and submits a single response turn to keep conversation state and `thought_signature` intact.
* **Built-in Local Tools:**
  * `list_dir` — explores directory trees inside the project workspace.
  * `read_file` — reads file contents with optional line ranges and context-size safeguards.
  * `write_file` — creates or updates files on disk.
  * `search_code` — fast codebase search powered by the `ignore` crate (respects `.gitignore`).
  * `run_command` — runs shell commands (e.g., `cmake`, `cargo`, `ctest`) with timeout handling and output capture.

---

## ⚠️ Security & Disclaimer

1. **Remote Code Execution & Prompt Injection:** Exposing `write_file` and `run_command` grants the model direct access to modify files and execute shell commands on your host machine. Do not use this tool on untrusted repositories that may contain prompt injections, and always keep interactive confirmation enabled for destructive actions.
2. **Workspace Sandboxing:** All file operations are canonicalized and strictly confined to the target workspace root directory to prevent path traversal.
3. **Terms of Service:** This project is intended strictly for personal local development workflows. Do not use it for automated scraping or exposing the web interface as a public API proxy.

---

## Prerequisites & Build

### System Dependencies
* **Rust** toolchain (install via [rustup.rs](https://rustup.rs))
* **Windows:** WebView2 Runtime (built into Windows 10/11)
* **Linux:** `libwebkit2gtk-4.1-dev` and `libgtk-3-dev`
* **macOS:** Built-in WKWebView (no extra packages required)

### Building from Source
```bash
git clone https://github.com<your-username>/aistudio-local-agent.git
cd aistudio-local-agent
cargo build --release
```

### Usage
Pass the path to your target project directory as an argument (defaults to the current directory `.`):
```bash
./target/release/aistudio-local-agent /path/to/your/project
```
Sign in to your Google account on the first launch; your session will be saved automatically in `./webview_data`.

---

## Google AI Studio Setup

1. Open the right-hand settings panel in Google AI Studio (`https://google.com`).
2. Enable **Function calling**, click **Edit**, and paste the following declarations:

```json
[
  {
    "name": "list_dir",
    "description": "Lists files and directories at a relative path inside the project workspace.",
    "parameters": {
      "type": "object",
      "properties": {
        "path": {
          "type": "string",
          "description": "Relative path from the project root (use '' or '.' for root)."
        }
      },
      "required": ["path"]
    }
  },
  {
    "name": "read_file",
    "description": "Reads the text content of a file in the workspace. Supports optional line ranges for large files.",
    "parameters": {
      "type": "object",
      "properties": {
        "file_path": { "type": "string" },
        "start_line": { "type": "integer" },
        "end_line": { "type": "integer" }
      },
      "required": ["file_path"]
    }
  },
  {
    "name": "write_file",
    "description": "Creates or overwrites a file in the workspace with the given content.",
    "parameters": {
      "type": "object",
      "properties": {
        "file_path": { "type": "string" },
        "content": { "type": "string" }
      },
      "required": ["file_path", "content"]
    }
  },
  {
    "name": "search_code",
    "description": "Searches for a substring or regex pattern across project files respecting .gitignore.",
    "parameters": {
      "type": "object",
      "properties": {
        "query": { "type": "string" },
        "subpath": { "type": "string" }
      },
      "required": ["query"]
    }
  },
  {
    "name": "run_command",
    "description": "Executes a shell command in the project root directory (e.g., build or test commands).",
    "parameters": {
      "type": "object",
      "properties": {
        "command": { "type": "string" }
      },
      "required": ["command"]
    }
  }
]
```

3. Add the following to **System instructions**:
```text
You have direct access to the local project workspace via tools: list_dir, read_file, write_file, search_code, and run_command. Never guess file contents or project structure—always inspect files before answering or making changes. Prefer search_code to locate symbols quickly, and read large files in chunks using start_line and end_line.
```

## License

MIT
