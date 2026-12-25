# Aether CLI & Swarm Operator Guide

Aether (`aether`) is a Rust execution harness engineered specifically for autonomous agent swarms rather than interactive human terminal sessions. Every subcommand exposes deterministic, scriptable stdout/stderr semantics, bounded exit/EOF guarantees, and kernel-enforced sandboxing where available.

---

## Subcommand Index

| Command | Purpose |
| --- | --- |
| `aether run [PROMPT]` | Run the native Rust agent loop against OpenAI OAuth/BYOK, Anthropic, OpenRouter, or Google GenAI |
| `aether wrap-claude [PROMPT]` | Run official `claude` CLI behind Aether's 1-tool `exec` MCP server, Seatbelt sandbox, output diet, `--done-check`, and multi-account failover |
| `aether note <SUBCMD>` | Record or inspect persistent working ledger entries (`fact`, `dead-end`, `hyp`, `resolve`, `target`, `show`) |
| `aether bg <SUBCMD>` | Manage detached async background jobs (`start`, `status`, `wait`, `tail`, `kill`, `list`) |
| `aether mcp-tools` | Expose Aether's sandboxed 1-tool `exec` over stdio MCP |
| `aether mcp <SUBCMD>` | Call tools on an external HTTP MCP server on demand (`list`, `help`, `call`) |
| `aether serve` | Run embeddable NDJSON-RPC 2.0 daemon (`--cleanup-on-eof`, `server/metrics`, explicit `turn/outcome`) |
| `aether receipt-service` | Run on-demand auto-idle local receipt deduplication service (0 processes when idle) |
| `aether auth <SUBCMD>` | Manage AES-256-GCM (`0600`) vault accounts (`login`, `device`, `add-key`, `add-cmd`, `status`, `logout`) |
| `aether setup` / `doctor` | Guided onboarding and environment/sandbox/shell diagnostics |
| `aether update` | Check (`--check`) or atomically self-update from SHA-256 verified GitHub releases (`--stable` by default / `--nightly` / `--tag TAG`) |
| `aether bench` | Run reproducible host microbenchmarks (startup, idle RSS, Turn-0 estimate, DAG throughput, compaction) |
| `aether inspect-prompt` | Inspect exact system prompt and tool schema token budget |
| `aether session` / `driver` / `apply-patch` | Session DAG inspection, built-in driver manifest listing, and deterministic patch application |

---

## 1. Native Agent Loop (`aether run`)

Pipe prompts via stdin (`echo "..." | aether run`) to avoid exposing task instructions in OS process lists (`ps`).

```sh
echo "Implement feature X and make all tests pass" | aether run \
  --provider openai \
  --model gpt-6.3-astra \
  --reasoning-effort medium \
  --effort-mode fixed \
  --workspace /path/to/repo \
  --sandbox auto \
  --sandbox-policy workspace-write \
  --done-check "cargo test --workspace" \
  --json
```

### Key Flags

| Flag | Default | Description |
| --- | --- | --- |
| `--provider <PROVIDER>` | `openai` | Provider target (`openai`, `anthropic`, `openrouter`, `google`) |
| `--model <MODEL>` | provider default | Exact model identifier |
| `--workspace <DIR>` | `.` | Workspace root enforced by PolicyGate & Seatbelt |
| `--sandbox <MODE>` | `auto` | `auto` (use OS Seatbelt when available), `strict` (fail closed without OS sandbox), `none` |
| `--sandbox-policy <POLICY>` | `workspace-write` | `read-only`, `workspace-write`, or `full-access` |
| `--read-root <PATH>` | none | Repeatable external read-only root (canonicalized; credential/vault paths always refused) |
| `--write-scratch <PATH>` | none | Opt-in external writable scratch directory exported as `AETHER_WRITE_SCRATCH` |
| `--done-check <CMD>` | none | Repeatable supervisor exit gate command (`@PATH` loads a spec file); agent cannot stop until exit 0 |
| `--done-check-file <PATH>` | none | File defining supervisor exit checks (`.aether/done-checks.json` or line-delimited commands) |
| `--done-check-max-retries <N>` | `6` | Maximum supervisor retry cycles (`0` = unlimited) |
| `--reasoning-effort <LEVEL>` | none | Lock model reasoning effort (`low`, `medium`, `high`, etc.) |
| `--effort-mode <MODE>` | `adaptive` | `adaptive` or `fixed` (keep `--effort-mode fixed` for reproducible benchmarks) |
| `--service-tier <TIER>` | none | Request service tier (e.g., `priority` / `fast`) |
| `--attach <PATH>` | none | Attach image or video (Skydive `mpdecimate` temporal delta grid for OpenAI/Anthropic, native `video/mp4` for Google) |
| `--ledger <PATH>` | run-scoped | Explicit path for persistent working ledger JSON |
| `--stream-idle-timeout <SEC>` | `300` | Mid-stream SSE stall timeout |
| `--connect-timeout <SEC>` | `15` | Provider connection timeout |
| `--sh-timeout <SEC>` | `0` | Default shell command timeout |
| `--exec-detach-after <SEC>` | `0` | Detach a long-running command into a background job |
| `--json` | off | Emit single final JSON summary object on stdout |

Timeout flags take whole seconds up to `31536000` (one year). `0` or `unlimited` removes the bound, and a larger value is a usage error (exit `2`).

### Mid-Stream Outage Recovery (`311bfa9+`)
- When a provider emits `HTTP 503`, `429`, `529`, or drops an SSE stream mid-response before any tool call has started (`tool_calls.is_empty()`), Aether discards the uncommitted partial text, honors `retry-after` / `retry-after-ms` (up to `600s`), fails over immediately when another healthy vault account exists, and retries only that turn without killing a multi-turn swarm run.

---

## 2. Claude Code Slim Wrapper (`aether wrap-claude`)

Wraps the official `claude` binary with `--setting-sources "" --strict-mcp-config --disable-slash-commands --no-chrome --tools ""`, replacing stock tool bloat with Aether's single sandboxed `mcp__aether__exec` tool (zero credential scraping).

```sh
export AETHER_CLAUDE_ACCOUNT_DIRS="/path/acct-1:/path/acct-2:/path/acct-3"

printf '%s' "Fix parser edge cases and pass tests" | aether wrap-claude \
  --model sonnet \
  --effort medium \
  --workspace /path/to/repo \
  --sandbox auto \
  --sandbox-policy workspace-write \
  --done-check "cargo test --workspace" \
  --events /tmp/worker-1.events.jsonl \
  --json
```

### Swarm Operator Flags

| Flag | Default | Description |
| --- | --- | --- |
| `--model <MODEL>` | `sonnet` | Model alias or full ID passed to official `claude` CLI |
| `--effort <LEVEL>` | `medium` | Reasoning effort forwarded to `claude` |
| `--claude-account-dir <DIR>` | env | Repeatable Claude config directory for multi-account pooling (or `AETHER_CLAUDE_ACCOUNT_DIRS`) |
| `--done-check <CMD>` | none | Supervisor exit gate; automatically switches initial session to persistent mode so retries cleanly `--resume <session_id>` |
| `--receipt-cache` | off | Reuse verified exit-0 `--done-check` receipts matching exact `(state_hash, cmd)` across swarm workers |
| `--baton-threshold <TOK>` | `0` | Optional context token threshold for clean tool-boundary session baton handoff (`0` = limit signals only) |
| `--baton-max <N>` | `0` | Maximum automatic baton handoffs (`0` = unlimited) |
| `--exec-detach-after <SEC>` | `0` | Auto-detach long-running `exec` commands into `bg` jobs after N seconds |
| `--events <PATH>` | none | Raw `stream-json` JSONL trace (skips high-volume partial delta frames) |
| `--substrate-events <PATH>` | none | Unified substrate JSONL event stream matching `aether run --events` |
| `-- <CLAUDE_ARGS>...` | none | Safe passthrough flags (permission-bypass flags are unconditionally stripped) |

### Multi-Account Failover & Quarantine
- Short-lived `429` / `529` / `rate_limit` / `overloaded` responses apply a short cooldown (`60s`) and rotate immediately to the next healthy account directory.
- Billing or auth failures (`401`, `403`, `past due`, `plan has ended`, `invalid_grant`) quarantine the dead slot for `3600s` (`1h`) so healthy swarm pool slots carry on uninterrupted.

---

## 3. Swarm Primitives: Ledgers, Background Jobs & Sandbox

### Per-Run Isolated Working Ledger (`aether note`)
```sh
aether note fact "Root cause isolated in wire SSE retry guard"
aether note dead-end "Retrying without dropping partial turn_text duplicates output"
aether note show
```
Each invocation isolates its ledger by default so concurrent workers never race on shared workspace notes. Pass `--ledger <PATH>` explicitly when handoff across sequential sessions is desired.

`aether note block "schema is missing" --needs "owner decision"` records a blocker. The parent `run` or `wrap-claude` process reports it as a `program_status` event (`state=waiting`, `reason=blocked`) on its next heartbeat.

### Swarm Roll-Up (`aether note merge`)
```sh
aether note merge --out report.json --capsule-tokens 4000 \
  --events parser=parser.substrate.jsonl \
  parser=parser.ledger.json lexer=lexer.ledger.json
```
- Input ledgers and event files are only read. `--out` may not point at an input.
- `--events` takes the substrate stream (`run --events`, `wrap-claude --substrate-events`), not the raw Claude trace. It supplies `final_text` and `usage`.
- Without `name=`, the worker name is the file name minus `.json` and `.ledger`. Duplicate names are rejected.
- The report has `workers[]`, `file_conflicts[]` (same path, different BLAKE3) and `capsule`, which is also printed to stdout.
- Exit `0` means every input was readable. If any input is missing or corrupt, the report is still written, the worker's `unreadable_error` is set and the command exits `1`.
- File lists cover `patch` and `apply_patch` only; writes made by other `exec` commands are not tracked.

### Detached Background Jobs (`aether bg`)
```sh
aether bg start -- cargo test --workspace
aether bg status <job-id>
aether bg wait <job-id>
aether bg tail <job-id>
aether bg kill <job-id>
```

### Kernel OS Seatbelt Boundaries (macOS)

| Policy | Writes Allowed | Denied |
| --- | --- | --- |
| `read-only` | Private per-session `0700` scratch (`TMPDIR`) + optional `--write-scratch` | Entire workspace, `/tmp`, vault, `$HOME` credentials |
| `workspace-write` | Workspace + `/tmp` + optional `--write-scratch` | `.aether/`, `.git/hooks`, `.git/config`, vault, `$HOME` credentials |
| `full-access` | Host paths outside vault | Aether encrypted vault |

Use `--sandbox strict` in CI or untrusted swarm pools to fail closed whenever OS-level Seatbelt enforcement is unavailable.

---

## 4. Environment Variables

| Variable | Effect |
| --- | --- |
| `AETHER_CLAUDE_ACCOUNT_DIRS` | Colon-separated (`:` on Unix, `;` on Windows) Claude config directories for `wrap-claude` failover pool |
| `AETHER_FOLD_MAX_CHARS` / `AETHER_FOLD_MAX_LINES` | Override `mcp-tools` deterministic output diet preview budget (default `16 KiB` / `240` lines; full raw output saved to overflow log) |
| `AETHER_LEDGER_PATH` | Default persistent working ledger path for `note` / `mcp-tools` |
| `AETHER_WRITE_SCRATCH` | Exported into sandboxed commands when `--write-scratch <PATH>` is configured |
| `AETHER_SHELL` | Override POSIX shell binary on Windows (`sh.exe` from Git for Windows) |
| `NO_COLOR` | Disable ANSI terminal colors |
