# zotero-mcp-stdio

A small stdio [MCP](https://modelcontextprotocol.io) server that AI apps (Claude Code, Claude Desktop, Codex, the ChatGPT desktop app, Cursor, VS Code) launch to reach a running Zotero. It ships inside Zotero; Zotero copies it to a stable per-user location on launch and registers it with AI apps when the user asks.

It holds no Zotero logic. It:

- serves the tool list from the `tools.json` Zotero writes into its profile, so the list is there whether or not Zotero is running, and server instructions: built-in ones, or Zotero's from `tools.json`. It checks the file every minute and after each call, and tells the AI app when the list changes, e.g. because another Zotero version started;
- forwards each tool call as MCP JSON-RPC to `POST http://127.0.0.1:<port>/mcp` on the running Zotero;
- starts Zotero when it isn't running, using the command Zotero recorded, in its own process group, and waits for it;
- turns every failure (Zotero not installed, not running, too old, waiting for the user to approve a request) into a tool result the model can read and relay. The one exception is a panic: release builds abort, and the AI app sees the server exit.

It speaks both protocol eras on stdio (2026-07-28 and the `initialize`-based 2025-11-25 and earlier) via [rmcp](https://crates.io/crates/rmcp), and always uses 2026-07-28 towards Zotero.

## Usage

```
zotero-mcp-stdio [--profile <DIR>] [--tools <FILE>] [--call-timeout <SECONDS>]
```

- `--profile`: Zotero profile directory. Only needed when several Zoteros run at once, with different profiles. Without it, the server uses the profile of a running Zotero, trying the default profile first, then the others in `profiles.ini` order; if Zotero isn't running, the default profile, chosen as in `Zotero.Profile.getDefaultInProfilesDir()`. A running Zotero is recognized by the lock Gecko holds on the profile (`.parentlock`, or `parent.lock` on Windows), so a profile outside `profiles.ini` is only used with `--profile`. `profiles.ini` is looked up where Gecko keeps it: `~/Library/Application Support/Zotero` (macOS), `%APPDATA%\Zotero\Zotero` (Windows), and on Linux `~/.zotero/zotero` if it exists, otherwise `$XDG_CONFIG_HOME/zotero/zotero`.
- `--tools`: tool definitions. Defaults to `tools.json` in the profile, or, if it has none, in the first profile that has one. If it can't be read, or breaks MCP's rules for tools (names of 1–128 `A-Za-z0-9_-.` characters, unique, object input schemas), the server exits with an error, so the AI app shows it as failed rather than as having no tools.
- `--call-timeout`: the longest one call may take, in seconds, including waiting for Zotero to start (default 50, under Codex's default 60-second tool limit). If the request never reached Zotero, the model is told it's safe to call again. If it did, for example while Zotero shows a consent dialog, the model is told the outcome is unknown and not to repeat the operation until it has asked the user or inspected the state with a read tool.

A call the AI app cancels stops before starting Zotero or sending the request. A request already sent can't be recalled.

Logs go to stderr.

## Files Zotero provides

`tools.json`, in the profile directory, rewritten on every Zotero launch:

```json
{
  "instructions": "…",
  "tools": [ { "name": "…", "description": "…", "inputSchema": { "type": "object" } } ]
}
```

`instructions` is optional and replaces the built-in server instructions. Apps that load tool definitions only when the model searches for them show the instructions up front, so they should say what the tools are for.

`zotero-mcp.json`, in the profile directory, rewritten on every Zotero launch. It's read on every call, and again while waiting for a started Zotero, so a profile created or a port changed after this server started is picked up. `version` is the file format; a sidecar with a format this build doesn't know is reported to the model as an error instead of being misread. Adding fields doesn't need a new format.

```json
{
  "version": 1,
  "zoteroVersion": "10.1",
  "port": 23119,
  "launch": { "command": "/usr/bin/open", "args": ["-a", "/Applications/Zotero.app"] }
}
```

## Requests to Zotero

One HTTP/1.1 `POST /mcp` per tool call, with `Host: 127.0.0.1:<port>`, no `Origin` header (Zotero's server drops browser requests), `Content-Type: application/json`, `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name`. The body is the client's `tools/call` params as received, including `requestState`, `inputResponses` and `_meta`. For clients on the older protocol, the `_meta` keys 2026-07-28 requires are added: the `clientInfo` the client sent in `initialize`, and no capabilities, so Zotero doesn't ask for input the client can't give.

Zotero identifies the AI app by `clientInfo.name` (for example `claude-code`), for per-app permissions. Apps name themselves, so this identifies an app rather than authenticating it: any local process can claim any name.

Zotero answers with a JSON-RPC response for the same `id`; anything else, including a redirect, is reported as an error. A 404 without a JSON-RPC error means the endpoint is missing or turned off; one with an error means Zotero doesn't implement the method, and the error is reported. Complete results and `input_required` results (for 2026-07-28 clients) are passed back; task results aren't supported yet.

## Building

```
cargo test
cargo clippy --all-targets
cargo build --release
```

`rust-toolchain.toml` pins the Rust version Zotero uses. CI runs formatting, clippy and tests on Linux. It builds every platform Zotero ships on native GitHub runners and publishes `ci/zotero-mcp-stdio/<commit>.zip` to the `zotero-download` bucket, laid out as:

```
mac/zotero-mcp-stdio            universal (arm64 + x86_64)
win-x64/zotero-mcp-stdio.exe
win-arm64/zotero-mcp-stdio.exe
win32/zotero-mcp-stdio.exe
linux-x64/zotero-mcp-stdio      static (musl)
linux-arm64/zotero-mcp-stdio    static (musl)
```

Binaries are unsigned; Zotero's `app/build.sh` signs them when packaging.
