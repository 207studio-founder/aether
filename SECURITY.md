# Security Policy & Threat Model

## Authentication & Commercial Terms Boundary
AETHER strictly separates credential paths via `aether_exec::AuthBoundary`:
1. `OfficialApiByok`: Official API keys (`aether auth add-key --key-stdin`) or local runtimes (Ollama/vLLM/llama.cpp).
2. `OfficialCliNative`: Wrapping official vendor CLIs (`claude`, `codex`, `gemini`, `pi`, `opencode`, `agy`) using their own native login flows with 0 extra wrapper bytes (`InjectionMode::Native`).
3. `UserConfiguredOAuthPool`: Standard RFC 7636 OAuth 2.0 PKCE (`S256`) and RFC 8628 Device Flow with user-supplied `client_id` / endpoints, or user-configured `ExternalCmd` bridges.

AETHER **never** embeds proprietary first-party CLI `client_id`s, **never** extracts or replays third-party CLI credential files, and **never** routes consumer subscription tokens in violation of provider terms.

## Local Credential Vault (`aether-auth`)
- Stored encrypted with **AES-256-GCM** using fresh OS-RNG 96-bit nonces per write (`vault.enc.json` + `vault.key`).
- Files and locks are created atomically via `O_CREAT | O_EXCL` with `0o600` POSIX permissions from birth and serialized across threads and processes using `Mutex` + `libc::flock`.
- `TokenSet`, `AccountRecord`, and `AcquiredAuth` redact sensitive token values in `Debug` output.
- Corrupted nonces or missing key files fail closed (`AuthError::Crypto`) rather than panicking or regenerating keys over an existing vault.

## Workspace & Execution Isolation (`aether-exec`)
- **Path confinement**: `PolicyGate` canonicalizes paths and blocks `..` escapes, out-of-workspace symlinks, and writes to `.aether/`, `.git/hooks/`, and `.git/config` even under `WorkspaceWrite`.
- **OS Sandbox**: macOS Seatbelt SBPL generation (`--sandbox strict` fails closed if Seatbelt is unavailable on host; `--sandbox auto` uses Seatbelt when supported; `--sandbox none` disables OS sandboxing explicitly). Workspace paths containing quotes, backslashes, parentheses, semicolons, or control characters are rejected before SBPL generation.
- **Child environment sanitization**: `sh` clears inherited parent environment variables (preventing `*_API_KEY` leakage) and forwards only a safe allowlist (`PATH`, `HOME`, `TERM`, `LANG`, `LC_ALL`, `TMPDIR`, `USER`, `CARGO_*`, `RUSTUP_*`).
- **Process group lifecycle**: `sh` spawns in a dedicated `setpgid` process group and reaps the group on timeout or lingering background pipe holders.
- **Isolated scratch dir (macOS Seatbelt `ReadOnly` only)**: commands get a private `0700` scratch directory exposed as `TMPDIR` and `TMPPREFIX`; the `mktemp` shim resolves inside it, so `/tmp` and `/var/tmp` stay denied. The profile emits the scratch path only if it is a real, already-canonical directory that does not overlap the workspace or vault (symlinks and non-canonical paths fall back to the strict profile), and denies write operations on the scratch root itself so a sandboxed command cannot remove, rename, chmod, or symlink-swap it. `WorkspaceWrite` continues to use the shared `/tmp`. macOS `/bin/sh` heredocs ignore `TMPDIR` and fail under `ReadOnly` (a one-line hint is appended); `zsh -fc` and `mktemp` work.
- **`/bin/ps` exception**: `/bin/ps` runs unsandboxed (`(with no-sandbox)`) only under `FullAccess`; `ReadOnly` and `WorkspaceWrite` profiles never exempt it.
- **Failure-reason redaction (`aether-cli` `wrap-claude`)**: failure reasons are reduced to one line with secrets redacted.
- **Stdin prompt hygiene**: prompts supplied on stdin stay out of `argv` and therefore out of process listings.
- **Untrusted workspace hooks**: `.aether/hooks.toml` is **disabled by default** and ignored unless `--trust-hooks` is explicitly passed.

## Network, Streaming & RPC Hardening
- **OAuth Loopback Server**: Binds strictly to `127.0.0.1:0`, checks `GET` + exact callback path, verifies constant-time CSRF `state`, HTML-escapes reflected errors, ignores unrelated probe requests (e.g. `/favicon.ico`), and enforces read + overall timeouts.
- **SSE & NDJSON-RPC Bounds**: `SseDecoder` (`2 MB` line / `4 MB` frame) and `aether serve` (`2 MB` line) enforce bounded buffers, reject invalid UTF-8 without panicking or crashing the server, and refuse to emit partial tool calls on truncated streams (`WireError::StreamClosed`).

## Pre-OSS Independent Security Audit Summary
Before public release, all 5 crates were independently audited read-only by **Astra (Codex CLI)** and **Claude (Claude Code CLI)** (`audits/astra-audit.md`, `audits/claude-audit.md`). All confirmed Critical, High, and Medium findings—including single-line `patch read` outline panic, background pipe timeout hang, tool receipt key scoping (`(turn_id, call_seq)`), untrusted `.aether/hooks.toml` execution, vault locking/creation mode/corrupted-nonce panic, `Retry-After` `Instant` overflow, truncated SSE tool-call emission, and RPC invalid UTF-8 / `session_id` path traversal—were fixed and covered by regression tests (`36/36` passing, `clippy -D warnings` clean).

## Reporting Vulnerabilities
Please open a private security advisory on GitHub or contact `security@207studio.dev` with reproduction steps before public disclosure.
