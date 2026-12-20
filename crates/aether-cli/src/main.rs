mod agent;
mod bench;
mod bg_cli;
mod config;
mod exit_hook;
mod gearshift;
mod limits;
mod loop_guard;
mod mcp;
mod mcp_bridge;
mod note_cli;
mod rpc;
mod substrate;
mod ui;

use agent::{AgentConfig, AgentEvent, AgentLoop};
use exit_hook::ExitHook;
use gearshift::{EffortMode, ModelRoute};
use substrate::{ClaudeAccountPool, EventSink, SubstrateEvent};
use ui::Ui;
use aether_auth::{
    build_auth_http_client, build_authorize_url, exchange_code, poll_device_token,
    request_device_code, AccountPool, AccountRecord, AuthMethod, BillingPolicy, CredentialVault,
    LoopbackServer,
    PkcePair, ProviderAuthSpec, TokenSet,
};
use aether_core::{
    current_rss_bytes, turn_zero_overhead_tokens, validate_session_id, workspace_ledger_path,
    AttemptIdentity, BlobStore, CompactionPolicy, SessionTree, TaskState, ToolReceiptLedger,
    SYSTEM_PROMPT,
};
use aether_exec::{
    builtin_manifests, ExecContext, HookRunner, ReceiptCacheClient, SandboxConfig, SandboxPolicy,
    SupervisorLauncher, AETHER_JOB_DIR_ENV, BG_RUNNER_SUBCOMMAND, DEFAULT_DAEMON_IDLE_SECS,
};
use aether_wire::{WireClient, WireTimeouts};
use base64::Engine as _;
use clap::{Parser, Subcommand, ValueEnum};
use config::AppPaths;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

const RUN_HEARTBEAT_SECS: u64 = 15;

fn run_heartbeat_interval() -> std::time::Duration {
    std::env::var("AETHER_HEARTBEAT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(|ms| std::time::Duration::from_millis(ms.max(50)))
        .unwrap_or_else(|| std::time::Duration::from_secs(RUN_HEARTBEAT_SECS))
}

fn value_enum_name<T: ValueEnum>(value: &T) -> String {
    value
        .to_possible_value()
        .map(|v| v.get_name().to_string())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum SandboxArg {
    Auto,
    Strict,
    None,
}

impl SandboxArg {
    fn cli_name(self) -> String {
        value_enum_name(&self)
    }
}

impl From<SandboxArg> for SandboxConfig {
    fn from(val: SandboxArg) -> Self {
        match val {
            SandboxArg::Auto => SandboxConfig::Auto,
            SandboxArg::Strict => SandboxConfig::MacOsSeatbelt,
            SandboxArg::None => SandboxConfig::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum SandboxPolicyArg {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

impl From<SandboxPolicyArg> for SandboxPolicy {
    fn from(val: SandboxPolicyArg) -> Self {
        match val {
            SandboxPolicyArg::ReadOnly => SandboxPolicy::ReadOnly,
            SandboxPolicyArg::WorkspaceWrite => SandboxPolicy::WorkspaceWrite,
            SandboxPolicyArg::FullAccess => SandboxPolicy::FullAccess,
        }
    }
}

impl SandboxPolicyArg {
    fn cli_name(self) -> String {
        value_enum_name(&self)
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum EffortModeArg {
    Adaptive,
    Fixed,
}

impl From<EffortModeArg> for EffortMode {
    fn from(val: EffortModeArg) -> Self {
        match val {
            EffortModeArg::Adaptive => EffortMode::Adaptive,
            EffortModeArg::Fixed => EffortMode::Fixed,
        }
    }
}

impl EffortModeArg {
    fn as_str(self) -> &'static str {
        match self {
            EffortModeArg::Adaptive => "adaptive",
            EffortModeArg::Fixed => "fixed",
        }
    }
}

fn format_expiry_status(expires_in_s: Option<i64>, method: &AuthMethod) -> String {
    match expires_in_s {
        None => "none".to_string(),
        Some(s) if s > 0 => format!("{s}s"),
        Some(s) if matches!(method, AuthMethod::OAuthPkce | AuthMethod::OAuthDevice) => {
            format!("expired ({}s ago, auto-refresh on next use)", s.unsigned_abs())
        }
        Some(s) => format!("expired ({}s ago)", s.unsigned_abs()),
    }
}

#[derive(Parser)]
#[command(
    name = "aether",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("AETHER_GIT_HASH"), ")"),
    about = "OAuth-subscription universal Rust agent harness"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Run {
        #[arg(help = "Task prompt; omit or pass `-` to read it from stdin")]
        prompt: Option<String>,
        #[arg(long, default_value = "openai")]
        provider: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "0")]
        max_turns: limits::LimitU64,
        #[arg(long, default_value_t = false, help = "Print a single final JSON summary object on stdout after the run finishes")]
        json: bool,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, value_enum, default_value = "workspace-write")]
        sandbox_policy: SandboxPolicyArg,
        #[arg(long, default_value_t = false)]
        trust_hooks: bool,
        #[arg(long, default_value = "0")]
        max_tokens: limits::LimitU32,
        #[arg(long, default_value = "0")]
        sh_timeout: limits::LimitU64,
        #[arg(long, default_value = "300")]
        stream_idle_timeout: limits::LimitU64,
        #[arg(long, default_value = "15")]
        connect_timeout: limits::LimitU64,
        #[arg(long)]
        reasoning_effort: Option<String>,
        #[arg(long)]
        service_tier: Option<String>,
        #[arg(long, value_enum, default_value = "adaptive")]
        effort_mode: EffortModeArg,
        #[arg(long, default_value_t = false, hide = true)]
        no_contract_gate: bool,
        #[arg(
            long = "done-check",
            value_name = "CMD",
            help = "Opt-in supervisor exit check command (repeatable; prefix with @PATH to load a spec file). Omitting allows immediate exit"
        )]
        done_check: Vec<String>,
        #[arg(
            long = "done-check-file",
            value_name = "PATH",
            help = "Opt-in file (e.g. .aether/done-checks.json or line-delimited commands) defining supervisor exit checks"
        )]
        done_check_file: Option<PathBuf>,
        #[arg(
            long = "done-check-max-retries",
            default_value_t = 6,
            help = "Maximum retry cycles when --done-check fails (0 = unlimited)"
        )]
        done_check_max_retries: usize,
        #[arg(long, default_value_t = false)]
        no_cow_rollback: bool,
        #[arg(long)]
        critic: Option<String>,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
        #[arg(
            long = "read-root",
            value_name = "PATH",
            help = "Authorize read-only access to an external directory (repeatable; canonicalized; Seatbelt denies writes there; credential/vault paths are refused)"
        )]
        read_root: Vec<PathBuf>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Opt-in writable scratch directory outside the workspace (exported as AETHER_WRITE_SCRATCH; writable under Seatbelt even with read-only policy)"
        )]
        write_scratch: Option<PathBuf>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Persistent working ledger JSON path (defaults to workspace-scoped ledger under Aether state dir; never wiped on exit)"
        )]
        ledger: Option<PathBuf>,
        #[arg(
            long = "exec-detach-after",
            default_value = "0",
            help = "Detach long-running exec calls into background jobs after N seconds (0 disables auto-detach)"
        )]
        exec_detach_after: limits::LimitU64,
        #[arg(
            long = "receipt-cache",
            default_value_t = false,
            help = "Reuse supervisor exit-0 done-check receipts matching exact (state_hash, cmd) across workers"
        )]
        receipt_cache: bool,
        #[arg(
            long,
            value_name = "PATH",
            help = "Append unified substrate JSONL events (session/turn/tool/heartbeat/done-check) to this path"
        )]
        events: Option<PathBuf>,
        #[arg(
            long = "route-orient",
            value_name = "PROVIDER:MODEL[:EFFORT]",
            help = "Optional step-level route override for orient/cruise exploration steps"
        )]
        route_orient: Option<String>,
        #[arg(
            long = "route-escalate",
            value_name = "PROVIDER:MODEL[:EFFORT]",
            help = "Optional step-level route override for synthesis/recovery/audit escalation steps"
        )]
        route_escalate: Option<String>,
    },
    ApplyPatch {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long, value_enum, default_value = "workspace-write")]
        sandbox_policy: SandboxPolicyArg,
    },
    #[command(
        disable_help_flag = true,
        about = "Record or inspect persistent working ledger entries (fact|dead-end|hyp|resolve|target|show)"
    )]
    Note {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    #[command(
        disable_help_flag = true,
        about = "Manage detached async jobs (start|status|wait|tail|kill|list)"
    )]
    Bg {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "ARGS"
        )]
        args: Vec<String>,
    },
    #[command(about = "Run on-demand auto-idle local receipt deduplication service (0 processes when idle)")]
    ReceiptService {
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long, default_value_t = DEFAULT_DAEMON_IDLE_SECS)]
        idle_timeout: u64,
    },
    Auth {
        #[command(subcommand)]
        sub: AuthCmd,
    },
    Session {
        #[command(subcommand)]
        sub: SessionCmd,
    },
    Driver {
        #[command(subcommand)]
        sub: DriverCmd,
    },
    Serve {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, default_value_t = false)]
        trust_hooks: bool,
        #[arg(long, default_value = "0")]
        max_turns: limits::LimitU64,
        #[arg(long, default_value = "0")]
        max_tokens: limits::LimitU32,
        #[arg(long, default_value = "0")]
        sh_timeout: limits::LimitU64,
        #[arg(long, default_value = "300")]
        stream_idle_timeout: limits::LimitU64,
        #[arg(long, default_value = "15")]
        connect_timeout: limits::LimitU64,
        #[arg(long, default_value = "8388608")]
        max_rpc_line_bytes: limits::LimitUsize,
        #[arg(long, value_enum)]
        effort_mode: Option<EffortModeArg>,
    },
    Bench,
    InspectPrompt,
    Doctor,
    Setup,
    #[command(
        disable_help_flag = true,
        about = "Call tools on an external HTTP MCP server on demand (list|help|call)"
    )]
    Mcp {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 0..,
            value_name = "ARGS"
        )]
        args: Vec<std::ffi::OsString>,
    },
    McpTools {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, value_enum, default_value = "workspace-write")]
        sandbox_policy: SandboxPolicyArg,
        #[arg(long, default_value_t = false)]
        trust_hooks: bool,
        #[arg(long, default_value = "0")]
        sh_timeout: limits::LimitU64,
        #[arg(
            long = "read-root",
            value_name = "PATH",
            help = "Authorize read-only access to an external directory (repeatable; canonicalized; Seatbelt denies writes there; credential/vault paths are refused)"
        )]
        read_root: Vec<PathBuf>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Opt-in writable scratch directory outside the workspace (exported as AETHER_WRITE_SCRATCH; writable under Seatbelt even with read-only policy)"
        )]
        write_scratch: Option<PathBuf>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Persistent working ledger JSON path (defaults to AETHER_LEDGER_PATH or workspace-scoped ledger)"
        )]
        ledger: Option<PathBuf>,
        #[arg(
            long = "exec-detach-after",
            default_value = "0",
            help = "Detach long-running exec calls into background jobs after N seconds (0 disables auto-detach)"
        )]
        exec_detach_after: limits::LimitU64,
    },
    WrapClaude {
        #[arg(
            help = "Task prompt; omit or pass `-` to read it from stdin (an argv prompt is visible in process lists)"
        )]
        prompt: Option<String>,
        #[arg(long, default_value = "sonnet")]
        model: String,
        #[arg(long, default_value = "medium")]
        effort: String,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, value_enum, default_value = "workspace-write")]
        sandbox_policy: SandboxPolicyArg,
        #[arg(long, default_value_t = false, help = "Print a single final JSON summary object on stdout after the run finishes")]
        json: bool,
        #[arg(
            long,
            default_value_t = 0,
            help = "Default shell timeout in seconds forwarded to mcp-tools (0 = unlimited)"
        )]
        sh_timeout: u64,
        #[arg(
            long,
            help = "Append raw stream-json lines from claude to this JSONL file (high-volume content_block_delta partial-message lines are skipped)"
        )]
        events: Option<PathBuf>,
        #[arg(
            long,
            help = "Resume an existing claude session id instead of starting a non-persistent one"
        )]
        resume: Option<String>,
        #[arg(
            long = "read-root",
            value_name = "PATH",
            help = "Authorize read-only access to an external directory (repeatable; canonicalized; Seatbelt denies writes there; credential/vault paths are refused)"
        )]
        read_root: Vec<PathBuf>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Opt-in writable scratch directory outside the workspace (exported as AETHER_WRITE_SCRATCH; writable under Seatbelt even with read-only policy)"
        )]
        write_scratch: Option<PathBuf>,
        #[arg(
            long,
            value_name = "TOKENS",
            default_value_t = 65_000,
            help = "Hand off to a fresh claude session with a persistent-ledger baton capsule once latest-turn context reaches this many tokens at a clean checkpoint (0 disables)"
        )]
        baton_threshold: u64,
        #[arg(
            long,
            value_name = "N",
            default_value = "0",
            help = "Maximum automatic baton handoffs per wrap-claude run (0 = unlimited; disable batons with --baton-threshold 0)"
        )]
        baton_max: limits::LimitU32,
        #[arg(
            long,
            value_name = "PATH",
            help = "Persistent working ledger JSON path shared across sessions and batons (defaults to workspace-scoped ledger)"
        )]
        ledger: Option<PathBuf>,
        #[arg(
            long = "done-check",
            value_name = "CMD",
            help = "Opt-in supervisor exit check command (repeatable; prefix with @PATH to load a spec file). Omitting allows immediate exit"
        )]
        done_check: Vec<String>,
        #[arg(
            long = "done-check-file",
            value_name = "PATH",
            help = "Opt-in file (e.g. .aether/done-checks.json or line-delimited commands) defining supervisor exit checks"
        )]
        done_check_file: Option<PathBuf>,
        #[arg(
            long = "done-check-max-retries",
            default_value_t = 6,
            help = "Maximum retry cycles when --done-check fails (0 = unlimited)"
        )]
        done_check_max_retries: usize,
        #[arg(
            long = "exec-detach-after",
            default_value_t = 0,
            help = "Detach long-running exec calls into background jobs after N seconds (0 disables)"
        )]
        exec_detach_after: u64,
        #[arg(
            long = "receipt-cache",
            default_value_t = false,
            help = "Reuse supervisor exit-0 done-check receipts matching exact (state_hash, cmd) across workers"
        )]
        receipt_cache: bool,
        #[arg(
            long = "substrate-events",
            value_name = "PATH",
            help = "Append unified substrate JSONL events (matching `aether run --events`) to this path"
        )]
        substrate_events: Option<PathBuf>,
        #[arg(
            long = "claude-account-dir",
            value_name = "DIR",
            help = "Claude config directory for multi-account pooling and 429 failover (repeatable; or AETHER_CLAUDE_ACCOUNT_DIRS)"
        )]
        claude_account_dir: Vec<PathBuf>,
        #[arg(
            last = true,
            help = "Extra arguments passed through to claude after `--` (permission-bypass flags are always dropped)"
        )]
        claude_args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    Login {
        #[arg(long)]
        provider: String,
        #[arg(long, default_value = "default")]
        label: String,
        #[arg(long)]
        auth_url: Option<String>,
        #[arg(long)]
        token_url: Option<String>,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long, default_value = "/callback")]
        callback_path: String,
        #[arg(long, default_value_t = false)]
        no_browser: bool,
    },
    Device {
        #[arg(long)]
        provider: String,
        #[arg(long, default_value = "default")]
        label: String,
        #[arg(long)]
        device_url: Option<String>,
        #[arg(long)]
        token_url: Option<String>,
        #[arg(long)]
        client_id: Option<String>,
    },
    AddKey {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        key: Option<String>,
        #[arg(long, default_value_t = false)]
        key_stdin: bool,
        #[arg(long, default_value = "default")]
        label: String,
    },
    AddCmd {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        cmd: String,
        #[arg(long, default_value = "cli-bridge")]
        label: String,
    },
    Status,
    Logout {
        #[arg(long)]
        id: String,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    List,
    Tree { session_id: String },
    Rewind {
        session_id: String,
        target: String,
        #[arg(long, default_value = "manual rewind")]
        note: String,
    },
}

#[derive(Subcommand)]
enum DriverCmd {
    List,
    Inspect { id: String },
}

fn cleanup_mcp_session_state(paths: &AppPaths, sid: &str) {
    if !sid.starts_with("mcp-") {
        return;
    }
    let files = [
        paths.state_dir.join(format!("{sid}.receipts.jsonl")),
        paths.state_dir.join(format!("{sid}.task.json")),
        paths.sessions_dir.join(format!("{sid}.jsonl")),
    ];
    for file in files {
        let _ = std::fs::remove_file(file);
    }
    for dir in [paths.state_dir.join(sid), paths.sessions_dir.join(sid)] {
        if dir.is_dir() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

pub(crate) fn default_cli_supervisor() -> SupervisorLauncher {
    #[cfg(test)]
    {
        SupervisorLauncher::resolve_default()
    }
    #[cfg(not(test))]
    {
        SupervisorLauncher::resolve_for_cli_binary()
    }
}

const POSITIONAL_PROMPT_WARNING: &str = "[aether wrap-claude] warning: a positional prompt is visible to other users in process lists; pipe it via stdin instead (echo \"...\" | aether wrap-claude)";

fn is_positional_prompt(arg: &Option<String>) -> bool {
    arg.as_deref().is_some_and(|p| p != "-")
}

fn resolve_prompt(
    arg: Option<String>,
    mut reader: impl Read,
    is_tty: bool,
) -> Result<String, String> {
    if let Some(prompt) = arg.filter(|p| p != "-") {
        return Ok(prompt);
    }
    if is_tty {
        return Err(
            "no prompt given: pass it as an argument or pipe it via stdin (stdin is a terminal)"
                .to_string(),
        );
    }
    let mut text = String::new();
    reader
        .read_to_string(&mut text)
        .map_err(|e| format!("read prompt from stdin: {e}"))?;
    if text.trim().is_empty() {
        return Err("prompt from stdin is empty".to_string());
    }
    Ok(text)
}

fn resolve_stdin_prompt(arg: Option<String>) -> Result<String, String> {
    let stdin = std::io::stdin();
    let is_tty = stdin.is_terminal();
    resolve_prompt(arg, stdin.lock(), is_tty)
}

fn authorize_operator_roots(
    workspace: &std::path::Path,
    vault_dir: &std::path::Path,
    read_roots: &[PathBuf],
    write_scratch: Option<&std::path::Path>,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), String> {
    let home = dirs::home_dir();
    let ws = workspace
        .canonicalize()
        .map_err(|e| format!("resolve workspace {}: {e}", workspace.display()))?;
    let mut roots: Vec<PathBuf> = Vec::new();
    for raw in read_roots {
        let root = aether_exec::authorize_operator_root(
            raw,
            aether_exec::OperatorRootKind::ReadRoot,
            &aether_exec::OperatorRootGuards {
                workspace: &ws,
                vault_dir: Some(vault_dir),
                home: home.as_deref(),
                disjoint_from: &roots,
            },
        )
        .map_err(|e| e.to_string())?;
        roots.push(root);
    }
    let scratch = match write_scratch {
        Some(raw) => Some(
            aether_exec::authorize_operator_root(
                raw,
                aether_exec::OperatorRootKind::WriteScratch,
                &aether_exec::OperatorRootGuards {
                    workspace: &ws,
                    vault_dir: Some(vault_dir),
                    home: home.as_deref(),
                    disjoint_from: &roots,
                },
            )
            .map_err(|e| e.to_string())?,
        ),
        None => None,
    };
    Ok((roots, scratch))
}

fn capability_line(
    policy: SandboxPolicy,
    sandbox: aether_exec::SandboxConfig,
    read_roots: &[PathBuf],
    write_scratch: Option<&std::path::Path>,
) -> String {
    let available = sandbox != SandboxConfig::None && aether_exec::macos_seatbelt_available();
    aether_exec::effective_capability_line(policy, sandbox, available, read_roots.len(), write_scratch)
}

fn exec_status_dir_from_env() -> Option<PathBuf> {
    std::env::var_os(aether_exec::EXEC_STATUS_DIR_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
}

fn operator_root_args(read_roots: &[PathBuf], write_scratch: Option<&std::path::Path>) -> Vec<String> {
    let mut args = Vec::new();
    for root in read_roots {
        args.push("--read-root".to_string());
        args.push(root.to_string_lossy().into_owned());
    }
    if let Some(dir) = write_scratch {
        args.push("--write-scratch".to_string());
        args.push(dir.to_string_lossy().into_owned());
    }
    args
}

fn run_apply_patch_cli_from_env() -> i32 {
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("failed to read stdin: {e}");
        return 1;
    }
    let workspace = std::env::var_os("AETHER_WORKSPACE")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let policy = match std::env::var("AETHER_SANDBOX_POLICY").ok().as_deref() {
        Some("read_only") => SandboxPolicy::ReadOnly,
        Some("full_access") => SandboxPolicy::FullAccess,
        _ => SandboxPolicy::WorkspaceWrite,
    };
    match aether_exec::run_apply_patch_stdin(&workspace, policy, &input) {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn main() {
    if std::env::args_os()
        .nth(1)
        .and_then(|s| s.to_str().map(|v| v == aether_exec::SUPERVISOR_SUBCOMMAND))
        .unwrap_or(false)
    {
        std::process::exit(aether_exec::supervisor::run_supervisor_main());
    }
    if std::env::args_os()
        .nth(1)
        .and_then(|s| s.to_str().map(|v| v == BG_RUNNER_SUBCOMMAND))
        .unwrap_or(false)
    {
        let job_dir = std::env::args_os()
            .nth(2)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let job_id = std::env::args().nth(3).unwrap_or_default();
        std::process::exit(aether_exec::run_bg_runner_main(&job_dir, &job_id));
    }
    if std::env::args_os()
        .next()
        .and_then(|s| {
            std::path::Path::new(&s)
                .file_stem()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("apply_patch"))
        })
        .unwrap_or(false)
    {
        std::process::exit(run_apply_patch_cli_from_env());
    }
    if std::env::args_os()
        .next()
        .is_some_and(|a| note_cli::is_note_shim_name(&a))
    {
        std::process::exit(note_cli::run_note_cli_from_env());
    }
    if std::env::args_os()
        .next()
        .is_some_and(|a| bg_cli::is_bg_shim_name(&a))
    {
        std::process::exit(bg_cli::run_bg_cli_from_env());
    }
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if argv.first().is_some_and(|a| mcp_bridge::is_shim_name(a)) {
        std::process::exit(mcp_bridge::run_blocking(argv));
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");
    if let Err(e) = rt.block_on(real_main()) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

async fn real_main() -> Result<(), String> {
    let cli = Cli::parse();
    let paths = AppPaths::resolve();

    match cli.cmd {
        Commands::InspectPrompt => {
            let (pt, tt, total) = turn_zero_overhead_tokens();
            println!("System Prompt ({pt} est. tokens):\n{SYSTEM_PROMPT}\n");
            println!("Turn-0 Fixed Overhead: {total} tokens (prompt={pt}, 1 tool={tt})");
            return Ok(());
        }
        Commands::ApplyPatch {
            workspace,
            sandbox_policy,
        } => {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|e| e.to_string())?;
            let out = aether_exec::run_apply_patch_stdin(&workspace, sandbox_policy.into(), &input)?;
            println!("{out}");
            return Ok(());
        }
        Commands::Note { args } => {
            let out = note_cli::run_note_cli(&args, None)?;
            if !out.is_empty() {
                println!("{out}");
            }
            return Ok(());
        }
        Commands::Bg { args } => {
            let out = bg_cli::run_bg_cli(&args, None).await?;
            if !out.is_empty() {
                println!("{out}");
            }
            return Ok(());
        }
        Commands::ReceiptService {
            socket,
            cache_dir,
            idle_timeout,
        } => {
            let cache_dir = cache_dir.unwrap_or_else(|| paths.state_dir.join("receipt-cache"));
            let socket = socket.unwrap_or_else(|| paths.state_dir.join("receipt-service.sock"));
            #[cfg(unix)]
            {
                return aether_exec::serve_auto_idle_receipt_daemon(
                    &socket,
                    &cache_dir,
                    std::time::Duration::from_secs(idle_timeout.max(1)),
                )
                .await;
            }
            #[cfg(not(unix))]
            {
                let _ = (socket, cache_dir, idle_timeout);
                return Err("receipt-service Unix socket daemon is only supported on Unix".into());
            }
        }
        Commands::Mcp { args } => {
            let mut argv = vec![std::ffi::OsString::from("aether mcp")];
            argv.extend(args);
            std::process::exit(mcp_bridge::run_cli(argv).await);
        }
        Commands::Bench => {
            return bench::run_bench_suite().await;
        }
        Commands::Driver { sub } => {
            let manifests = builtin_manifests();
            match sub {
                DriverCmd::List => {
                    for (id, m) in manifests {
                        println!(
                            "{id:14} transport={:?} binary={} boundary={:?} zero_idle={}",
                            m.transport, m.binary, m.auth_boundary, m.zero_idle_reap
                        );
                    }
                }
                DriverCmd::Inspect { id } => {
                    let m = manifests
                        .get(&id)
                        .ok_or_else(|| format!("unknown driver: {id}"))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(m).map_err(|e| e.to_string())?
                    );
                }
            }
            return Ok(());
        }
        Commands::McpTools {
            workspace,
            sandbox,
            sandbox_policy,
            trust_hooks,
            sh_timeout,
            read_root,
            write_scratch,
            ledger,
            exec_detach_after,
        } => {
            let (read_roots, write_scratch) = authorize_operator_roots(
                &workspace,
                &paths.vault_dir,
                &read_root,
                write_scratch.as_deref(),
            )?;
            let sandbox_cfg: SandboxConfig = sandbox.into();
            eprintln!(
                "[aether] sandbox: {}",
                capability_line(sandbox_policy.into(), sandbox_cfg, &read_roots, write_scratch.as_deref())
            );
            let sid = format!("mcp-{}", &Uuid::new_v4().simple().to_string()[..12]);
            let blobs = BlobStore::new(&paths.blobs_dir).map_err(|e| e.to_string())?;
            let tree = SessionTree::open_or_create(&paths.sessions_dir, &sid)
                .map_err(|e| e.to_string())?;
            let receipt_ledger = ToolReceiptLedger::open_or_create(
                paths.state_dir.join(format!("{sid}.receipts.jsonl")),
            )
            .map_err(|e| e.to_string())?;
            let ledger_path = ledger
                .or_else(|| {
                    std::env::var_os(aether_exec::AETHER_LEDGER_PATH_ENV)
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| workspace_ledger_path(&paths.state_dir, &workspace));
            let job_dir = std::env::var_os(AETHER_JOB_DIR_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| paths.state_dir.join("jobs").join(&sid));
            let state = TaskState::load_or_create(&ledger_path, &sid, "mcp-tools")
                .map_err(|e| e.to_string())?;
            let hooks =
                HookRunner::load_from_workspace(&workspace, trust_hooks).map_err(|e| e.to_string())?;
            let identity = AttemptIdentity::new(&sid, "mcp_1", "turn_1");
            let ctx = Arc::new(
                ExecContext::new(
                    workspace,
                    sandbox_policy.into(),
                    sandbox.into(),
                    hooks,
                    blobs,
                    tree,
                    receipt_ledger,
                    state,
                    identity.attempt_id.clone(),
                )
                .with_vault_dir(paths.vault_dir.clone())
                .with_operator_roots(read_roots, write_scratch)
                .with_exec_status_dir(exec_status_dir_from_env())
                .with_ledger_path(Some(ledger_path.clone()))
                .with_job_dir(Some(job_dir))
                .with_supervisor(default_cli_supervisor()),
            );
            ctx.set_default_shell_timeout(sh_timeout.0);
            ctx.set_default_detach_after(exec_detach_after.0);
            let served = mcp::run_mcp_tools_server(ctx.clone()).await;
            if let Ok(st) = ctx.task_state.lock() {
                let _ = st.save_locked_merge(&ledger_path);
            }
            if served.is_ok() {
                cleanup_mcp_session_state(&paths, &sid);
            }
            return served;
        }
        Commands::WrapClaude {
            prompt,
            model,
            effort,
            workspace,
            sandbox,
            sandbox_policy,
            json,
            sh_timeout,
            events,
            resume,
            read_root,
            write_scratch,
            baton_threshold,
            baton_max,
            ledger,
            done_check,
            done_check_file,
            done_check_max_retries,
            exec_detach_after,
            receipt_cache,
            substrate_events,
            claude_account_dir,
            claude_args,
        } => {
            let sandbox_name = sandbox.cli_name();
            let sandbox_policy_name = sandbox_policy.cli_name();
            let (read_roots, write_scratch) = authorize_operator_roots(
                &workspace,
                &paths.vault_dir,
                &read_root,
                write_scratch.as_deref(),
            )?;
            let capability = capability_line(
                sandbox_policy.into(),
                sandbox.into(),
                &read_roots,
                write_scratch.as_deref(),
            );
            let operator_args = operator_root_args(&read_roots, write_scratch.as_deref());
            let ledger_path = ledger.unwrap_or_else(|| workspace_ledger_path(&paths.state_dir, &workspace));
            let job_dir = paths
                .state_dir
                .join("jobs")
                .join(format!("wc-{}", &Uuid::new_v4().simple().to_string()[..8]));
            let receipt_client = receipt_cache.then(|| {
                ReceiptCacheClient::new(
                    paths.state_dir.join("receipt-cache"),
                    Some(paths.state_dir.join("receipt-service.sock")),
                )
            });
            let exit_hook = ExitHook::from_cli(
                &workspace,
                &done_check,
                done_check_file.as_deref(),
                done_check_max_retries,
            )?
            .with_receipt_cache(receipt_client);
            let hook_ctx = if exit_hook.is_enabled() {
                let sid = format!("hook-{}", &Uuid::new_v4().simple().to_string()[..8]);
                let blobs = BlobStore::new(&paths.blobs_dir).map_err(|e| e.to_string())?;
                let tree = SessionTree::open_or_create(&paths.sessions_dir, &sid)
                    .map_err(|e| e.to_string())?;
                let receipt_ledger = ToolReceiptLedger::open_or_create(
                    paths.state_dir.join(format!("{sid}.receipts.jsonl")),
                )
                .map_err(|e| e.to_string())?;
                let state = TaskState::load_or_create(&ledger_path, &sid, "wrap-claude-done-check")
                    .map_err(|e| e.to_string())?;
                let hooks = HookRunner::load_from_workspace(&workspace, false)
                    .map_err(|e| e.to_string())?;
                let identity = AttemptIdentity::new(&sid, "hook_1", "turn_1");
                let ctx = Arc::new(
                    ExecContext::new(
                        &workspace,
                        sandbox_policy.into(),
                        sandbox.into(),
                        hooks,
                        blobs,
                        tree,
                        receipt_ledger,
                        state,
                        identity.attempt_id,
                    )
                    .with_vault_dir(paths.vault_dir.clone())
                    .with_operator_roots(read_roots, write_scratch)
                    .with_ledger_path(Some(ledger_path.clone()))
                    .with_job_dir(Some(job_dir.clone()))
                    .with_supervisor(default_cli_supervisor()),
                );
                if sh_timeout > 0 {
                    ctx.set_default_shell_timeout(Some(sh_timeout));
                }
                Some(ctx)
            } else {
                None
            };
            let event_sink = match substrate_events.as_deref() {
                Some(p) => Some(EventSink::open(p)?),
                None => None,
            };
            let claude_pool = ClaudeAccountPool::from_cli_or_env(
                &claude_account_dir,
                paths.state_dir.join("pool-cooldowns.json"),
            );
            let claude_pool = (claude_pool.len() > 0).then_some(claude_pool);
            if is_positional_prompt(&prompt) {
                eprintln!("{POSITIONAL_PROMPT_WARNING}");
            }
            let prompt = resolve_stdin_prompt(prompt)?;
            return mcp::run_wrap_claude(mcp::WrapClaudeOptions {
                prompt: &prompt,
                model: &model,
                effort: &effort,
                workspace: &workspace,
                sandbox_name: &sandbox_name,
                sandbox_policy_name: &sandbox_policy_name,
                json_output: json,
                sh_timeout,
                exec_detach_after,
                events_path: events.as_deref(),
                resume: resume.as_deref(),
                claude_args: &claude_args,
                capability: &capability,
                operator_args: &operator_args,
                baton_threshold,
                baton_max: baton_max.0,
                ledger_path: Some(&ledger_path),
                job_dir: Some(&job_dir),
                substrate_events: event_sink,
                claude_pool,
                exit_hook: exit_hook.is_enabled().then_some(exit_hook),
                hook_ctx,
            })
            .await;
        }
        _ => {}
    }

    let specs = ProviderAuthSpec::load_with_overrides(Some(&paths.providers_toml))
        .map_err(|e| e.to_string())?;
    let vault = CredentialVault::new(&paths.vault_dir);
    let auth_http = build_auth_http_client().map_err(|e| e.to_string())?;
    let (connect_timeout_s, stream_idle_timeout_s) = match &cli.cmd {
        Commands::Run {
            connect_timeout,
            stream_idle_timeout,
            ..
        }
        | Commands::Serve {
            connect_timeout,
            stream_idle_timeout,
            ..
        } => (connect_timeout.0, stream_idle_timeout.0),
        _ => (Some(15), Some(300)),
    };
    let mut wire_http_builder = reqwest::Client::builder();
    if let Some(secs) = connect_timeout_s {
        wire_http_builder = wire_http_builder.connect_timeout(std::time::Duration::from_secs(secs));
    }
    let wire_http = wire_http_builder.build().map_err(|e| e.to_string())?;
    let pool = Arc::new(
        AccountPool::load(vault, specs.clone(), auth_http.clone())
            .map_err(|e| e.to_string())?
            .with_cooldown_store(paths.state_dir.join("pool-cooldowns.json")),
    );
    let wire = Arc::new(WireClient::with_timeouts(
        wire_http,
        pool.clone(),
        WireTimeouts {
            stream_idle_timeout: stream_idle_timeout_s.map(std::time::Duration::from_secs),
        },
    ));

    match cli.cmd {
        Commands::Auth { sub } => match sub {
            AuthCmd::Login {
                provider,
                label,
                auth_url,
                token_url,
                client_id,
                callback_path,
                no_browser,
            } => {
                let mut spec = specs
                    .get(&provider)
                    .cloned()
                    .ok_or_else(|| format!("unknown provider: {provider}"))?;
                if let Some(u) = auth_url {
                    spec.auth_url = Some(u);
                }
                if let Some(u) = token_url {
                    spec.token_url = Some(u);
                }
                if let Some(c) = client_id {
                    spec.client_id = Some(c);
                }
                let tok = perform_oauth_login(
                    &spec,
                    &paths.vault_dir,
                    &auth_http,
                    &callback_path,
                    no_browser,
                )
                .await?;
                let id = format!("{provider}-{}", &Uuid::new_v4().simple().to_string()[..6]);
                pool.add_or_update(AccountRecord {
                    id: id.clone(),
                    provider,
                    label,
                    method: AuthMethod::OAuthPkce,
                    token: Some(tok.token),
                    external_cmd: None,
                    model_override: None,
                    oauth_client_id: tok.issued_client_id,
                })
                .map_err(|e| e.to_string())?;
                println!("Saved PKCE OAuth account: {id}");
            }
            AuthCmd::Device {
                provider,
                label,
                device_url,
                token_url,
                client_id,
            } => {
                let mut spec = specs
                    .get(&provider)
                    .cloned()
                    .ok_or_else(|| format!("unknown provider: {provider}"))?;
                if let Some(u) = device_url {
                    spec.device_url = Some(u);
                }
                if let Some(u) = token_url {
                    spec.token_url = Some(u);
                }
                if let Some(c) = client_id {
                    spec.client_id = Some(c);
                }
                let dev = request_device_code(&auth_http, &spec)
                    .await
                    .map_err(|e| e.to_string())?;
                println!(
                    "Visit {} and enter code: {}",
                    dev.verification_uri_complete
                        .as_deref()
                        .unwrap_or(&dev.verification_uri),
                    dev.user_code
                );
                let tok = poll_device_token(&auth_http, &spec, &dev, None)
                    .await
                    .map_err(|e| e.to_string())?;
                let id = format!("{provider}-{}", &Uuid::new_v4().simple().to_string()[..6]);
                pool.add_or_update(AccountRecord {
                    id: id.clone(),
                    provider,
                    label,
                    method: AuthMethod::OAuthDevice,
                    token: Some(tok),
                    external_cmd: None,
                    model_override: None,
                    oauth_client_id: None,
                })
                .map_err(|e| e.to_string())?;
                println!("Saved Device OAuth account: {id}");
            }
            AuthCmd::AddKey {
                provider,
                key,
                key_stdin,
                label,
            } => {
                let key_val = if key_stdin {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| e.to_string())?;
                    let trimmed = buf.trim().to_string();
                    if trimmed.is_empty() {
                        return Err("empty key on stdin".into());
                    }
                    trimmed
                } else if let Some(k) = key {
                    k
                } else {
                    return Err("provide --key or --key-stdin".into());
                };
                let id = format!("{provider}-{}", &Uuid::new_v4().simple().to_string()[..6]);
                pool.add_or_update(AccountRecord {
                    id: id.clone(),
                    provider,
                    label,
                    method: AuthMethod::ApiKey,
                    token: Some(TokenSet {
                        access_token: key_val,
                        refresh_token: None,
                        expires_at_epoch_s: None,
                        token_type: Some("Bearer".into()),
                        scope: None,
                    }),
                    external_cmd: None,
                    model_override: None,
                    oauth_client_id: None,
                })
                .map_err(|e| e.to_string())?;
                println!("Saved API key account: {id}");
            }
            AuthCmd::AddCmd {
                provider,
                cmd,
                label,
            } => {
                let id = format!("{provider}-{}", &Uuid::new_v4().simple().to_string()[..6]);
                pool.add_or_update(AccountRecord {
                    id: id.clone(),
                    provider,
                    label,
                    method: AuthMethod::ExternalCmd,
                    token: None,
                    external_cmd: Some(cmd),
                    model_override: None,
                    oauth_client_id: None,
                })
                .map_err(|e| e.to_string())?;
                println!("Saved external command bridge account: {id}");
            }
            AuthCmd::Status => {
                let list = pool.list_status();
                if list.is_empty() {
                    println!("No accounts configured.");
                } else {
                    for s in list {
                        println!(
                            "{} | provider={} | label={} | method={:?} | cooldown={}s | expires_in={}",
                            s.id,
                            s.provider,
                            s.label,
                            s.method,
                            s.cooldown_remaining_s,
                            format_expiry_status(s.expires_in_s, &s.method)
                        );
                    }
                }
            }
            AuthCmd::Logout { id } => {
                let removed = pool.remove(&id).map_err(|e| e.to_string())?;
                println!("removed={removed}");
            }
        },
        Commands::Session { sub } => match sub {
            SessionCmd::List => {
                if paths.sessions_dir.exists() {
                    for entry in std::fs::read_dir(&paths.sessions_dir).map_err(|e| e.to_string())? {
                        let entry = entry.map_err(|e| e.to_string())?;
                        if let Some(name) = entry.file_name().to_str() {
                            if let Some(id) = name.strip_suffix(".jsonl") {
                                println!("{id}");
                            }
                        }
                    }
                }
            }
            SessionCmd::Tree { session_id } => {
                let tree = SessionTree::open_or_create(&paths.sessions_dir, &session_id)
                    .map_err(|e| e.to_string())?;
                print!("{}", tree.render_tree());
            }
            SessionCmd::Rewind {
                session_id,
                target,
                note,
            } => {
                let mut tree = SessionTree::open_or_create(&paths.sessions_dir, &session_id)
                    .map_err(|e| e.to_string())?;
                let new_head = tree.rewind(&target, note).map_err(|e| e.to_string())?;
                println!("rewound session {session_id} to {target}; new head={new_head}");
            }
        },
        Commands::Serve {
            workspace,
            sandbox,
            trust_hooks,
            max_turns,
            max_tokens,
            sh_timeout,
            max_rpc_line_bytes,
            effort_mode,
            ..
        } => {
            let resolved_effort_mode = match effort_mode {
                Some(mode) => mode.into(),
                None => match std::env::var("AETHER_EFFORT_MODE")
                    .ok()
                    .as_deref()
                    .map(str::trim)
                {
                    Some(v) if v.eq_ignore_ascii_case("fixed") => EffortMode::Fixed,
                    _ => EffortMode::Adaptive,
                },
            };
            rpc::run_rpc_stdio(
                paths,
                pool,
                wire,
                workspace,
                sandbox.into(),
                trust_hooks,
                rpc::RpcLimits {
                    default_max_turns: max_turns.0,
                    default_max_tokens: max_tokens.0,
                    default_shell_timeout_s: sh_timeout.0,
                    max_rpc_line_bytes: max_rpc_line_bytes.0,
                    effort_mode: resolved_effort_mode,
                },
            )
            .await?;
        }
        Commands::Run {
            prompt,
            provider,
            model,
            workspace,
            session,
            max_turns,
            json,
            sandbox,
            sandbox_policy,
            trust_hooks,
            reasoning_effort,
            service_tier,
            effort_mode,
            no_contract_gate: _,
            done_check,
            done_check_file,
            done_check_max_retries,
            no_cow_rollback,
            critic,
            max_tokens,
            sh_timeout,
            stream_idle_timeout,
            connect_timeout: _,
            attach,
            read_root,
            write_scratch,
            ledger,
            exec_detach_after,
            receipt_cache,
            events,
            route_orient,
            route_escalate,
        } => {
            let parsed_route_orient = match route_orient.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(spec) => Some(ModelRoute::parse(spec)?),
                None => None,
            };
            let parsed_route_escalate = match route_escalate.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(spec) => Some(ModelRoute::parse(spec)?),
                None => None,
            };
            let event_sink = match events.as_deref() {
                Some(p) => Some(EventSink::open(p)?),
                None => None,
            };
            let parsed_critic = match critic.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(spec_str) => {
                    let (p, m) = spec_str
                        .split_once(':')
                        .map(|(a, b)| (a.trim(), b.trim()))
                        .filter(|(a, b)| !a.is_empty() && !b.is_empty())
                        .ok_or_else(|| format!("invalid --critic `{spec_str}`: expected provider:model"))?;
                    Some((p.to_string(), m.to_string()))
                }
                None => None,
            };
            let prompt = resolve_stdin_prompt(prompt)?;
            let attachments = load_media_attachments(&attach, &provider)?;
            let effective_prompt = if attachments.notes.is_empty() {
                prompt.clone()
            } else {
                format!("{}\n\n{}", prompt, attachments.notes.join("\n"))
            };
            let sid = session.unwrap_or_else(|| {
                format!("s-{}", &Uuid::new_v4().simple().to_string()[..8])
            });
            validate_session_id(&sid).map_err(|e| e.to_string())?;
            let resolved_model = model
                .or_else(|| pool.spec(&provider).map(|s| s.default_model.clone()))
                .unwrap_or_else(|| "gpt-6.1-terra".into());

            let blobs = BlobStore::new(&paths.blobs_dir).map_err(|e| e.to_string())?;
            let tree = SessionTree::open_or_create(&paths.sessions_dir, &sid)
                .map_err(|e| e.to_string())?;
            let receipt_ledger = ToolReceiptLedger::open_or_create(
                paths.state_dir.join(format!("{sid}.receipts.jsonl")),
            )
            .map_err(|e| e.to_string())?;
            let task_state_path = ledger
                .unwrap_or_else(|| workspace_ledger_path(&paths.state_dir, &workspace));
            let state = TaskState::load_or_create(&task_state_path, &sid, &prompt)
                .map_err(|e| e.to_string())?;
            let (read_roots, write_scratch) = authorize_operator_roots(
                &workspace,
                &paths.vault_dir,
                &read_root,
                write_scratch.as_deref(),
            )?;
            let sandbox_cfg: SandboxConfig = sandbox.into();
            eprintln!(
                "[aether] sandbox: {}",
                capability_line(sandbox_policy.into(), sandbox_cfg, &read_roots, write_scratch.as_deref())
            );
            let receipt_client = receipt_cache.then(|| {
                ReceiptCacheClient::new(
                    paths.state_dir.join("receipt-cache"),
                    Some(paths.state_dir.join("receipt-service.sock")),
                )
            });
            let exit_hook = ExitHook::from_cli(
                &workspace,
                &done_check,
                done_check_file.as_deref(),
                done_check_max_retries,
            )?
            .with_receipt_cache(receipt_client);
            let job_dir = paths.state_dir.join("jobs").join(&sid);
            if let Some(sink) = &event_sink {
                sink.emit(&SubstrateEvent::SessionStart {
                    engine: "run".into(),
                    provider: provider.clone(),
                    model: resolved_model.clone(),
                    workspace: workspace.to_string_lossy().into_owned(),
                    ledger_path: task_state_path.to_string_lossy().into_owned(),
                    job_dir: job_dir.to_string_lossy().into_owned(),
                    ts_ms: substrate::now_ms(),
                });
            }
            let exec_status_dir = tempfile::Builder::new()
                .prefix("aether-exec-status-")
                .tempdir()
                .ok();
            let exec_status_path = exec_status_dir.as_ref().map(|d| d.path().to_path_buf());
            let hooks =
                HookRunner::load_from_workspace(&workspace, trust_hooks).map_err(|e| e.to_string())?;
            let identity = AttemptIdentity::new(&sid, "run_1", "turn_1");
            let ctx = Arc::new(
                ExecContext::new(
                    workspace,
                    sandbox_policy.into(),
                    sandbox.into(),
                    hooks,
                    blobs,
                    tree,
                    receipt_ledger,
                    state,
                    identity.attempt_id.clone(),
                )
                .with_vault_dir(paths.vault_dir.clone())
                .with_operator_roots(read_roots, write_scratch)
                .with_exec_status_dir(exec_status_path.clone())
                .with_ledger_path(Some(task_state_path.clone()))
                .with_job_dir(Some(job_dir))
                .with_supervisor(default_cli_supervisor()),
            );
            ctx.set_default_shell_timeout(sh_timeout.0);
            ctx.set_default_detach_after(exec_detach_after.0);
            let usage_log_path = paths.state_dir.join(format!("{sid}.usage.jsonl"));
            let mut agent = AgentLoop::new(wire, ctx, identity, Some(task_state_path))
                .with_effort_mode(effort_mode.into())
                .with_route_overrides(parsed_route_orient, parsed_route_escalate)
                .with_exit_hook(exit_hook)
                .with_cow_rollback(!no_cow_rollback)
                .with_usage_log_path(usage_log_path)
                .with_critic(parsed_critic);

            let ui = Ui::detect();
            if !json {
                ui.print_banner(env!("CARGO_PKG_VERSION"), &provider, &resolved_model);
            }
            let (tx, mut rx) = mpsc::channel(64);
            let status_dir_for_hb = exec_status_path.clone();
            let sink_for_printer = event_sink.clone();
            let hb_period = run_heartbeat_interval();
            let run_started = std::time::Instant::now();
            let printer_handle = tokio::spawn(async move {
                let ui = Ui::detect();
                let started = std::time::Instant::now();
                let mut last_stderr = std::time::Instant::now();
                let mut active_tools: std::collections::HashMap<String, (String, String, std::time::Instant)> =
                    std::collections::HashMap::new();
                let mut turns = 0u64;
                let mut latest_ctx = 0u64;
                let mut ticker = tokio::time::interval_at(
                    tokio::time::Instant::now() + hb_period,
                    hb_period,
                );
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        ev_opt = rx.recv() => {
                            let Some(ev) = ev_opt else { break; };
                            match ev {
                                AgentEvent::TextDelta(d) => {
                                    if !json {
                                        print!("{d}");
                                        let _ = std::io::stdout().flush();
                                    }
                                }
                                AgentEvent::ToolStart { name, id, arguments } => {
                                    let cmd_preview = arguments
                                        .get("cmd")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.lines().next().unwrap_or("").chars().take(80).collect::<String>())
                                        .unwrap_or_default();
                                    if let Some(sink) = &sink_for_printer {
                                        sink.emit(&SubstrateEvent::ToolStart {
                                            engine: "run".into(),
                                            name: name.clone(),
                                            id: id.clone(),
                                            cmd_preview: cmd_preview.clone(),
                                            ts_ms: substrate::now_ms(),
                                        });
                                    }
                                    active_tools.insert(id.clone(), (name.clone(), cmd_preview, std::time::Instant::now()));
                                    if json {
                                        eprintln!("[aether] tool start {name} ({id})");
                                    } else {
                                        ui.print_tool_start(&name, &id);
                                    }
                                    last_stderr = std::time::Instant::now();
                                }
                                AgentEvent::ToolEnd { name, id, is_error, .. } => {
                                    active_tools.remove(&id);
                                    if let Some(sink) = &sink_for_printer {
                                        sink.emit(&SubstrateEvent::ToolEnd {
                                            engine: "run".into(),
                                            name: name.clone(),
                                            id: id.clone(),
                                            is_error,
                                            ts_ms: substrate::now_ms(),
                                        });
                                    }
                                    if json {
                                        eprintln!("[aether] tool end {name} err={is_error}");
                                    } else {
                                        ui.print_tool_end(&name, is_error);
                                    }
                                    last_stderr = std::time::Instant::now();
                                }
                                AgentEvent::MeterLine(m) => {
                                    turns += 1;
                                    if json {
                                        eprintln!("[aether] {m}");
                                    } else {
                                        ui.print_meter(&m);
                                    }
                                    last_stderr = std::time::Instant::now();
                                }
                                AgentEvent::Usage {
                                    provider,
                                    model,
                                    effort,
                                    route_reason,
                                    input_tokens,
                                    output_tokens,
                                    cache_read_tokens,
                                    cache_write_tokens,
                                    context_tokens,
                                    ..
                                } => {
                                    latest_ctx = context_tokens;
                                    if let Some(sink) = &sink_for_printer {
                                        sink.emit(&SubstrateEvent::TurnUsage {
                                            engine: "run".into(),
                                            step: turns,
                                            provider,
                                            model,
                                            effort,
                                            route_reason: Some(route_reason),
                                            input_tokens,
                                            output_tokens,
                                            cache_read_tokens,
                                            cache_write_tokens,
                                            context_tokens,
                                            wall_s: started.elapsed().as_secs_f64(),
                                            ts_ms: substrate::now_ms(),
                                        });
                                    }
                                }
                                AgentEvent::TurnDone { .. }
                                | AgentEvent::Steered { .. }
                                | AgentEvent::ContextCompacted { .. } => {}
                                AgentEvent::LoopFallback { kind, stage, summary } => {
                                    eprintln!("[loop-guard stage {stage} ({kind})] {summary}");
                                    last_stderr = std::time::Instant::now();
                                }
                                AgentEvent::DoneCheck { passed, attempt, summary } => {
                                    if let Some(sink) = &sink_for_printer {
                                        sink.emit(&SubstrateEvent::DoneCheck {
                                            engine: "run".into(),
                                            passed,
                                            attempt,
                                            summary: summary.clone(),
                                            ts_ms: substrate::now_ms(),
                                        });
                                    }
                                    eprintln!("[aether] done-check pass={passed} attempt={attempt} {summary}");
                                    last_stderr = std::time::Instant::now();
                                }
                                AgentEvent::Error(e) => {
                                    if json {
                                        eprintln!("[aether] error: {e}");
                                    } else {
                                        ui.print_error(&e);
                                    }
                                    last_stderr = std::time::Instant::now();
                                }
                            }
                        }
                        _ = ticker.tick() => {
                            if last_stderr.elapsed() < hb_period {
                                continue;
                            }
                            let wall_s = started.elapsed().as_secs();
                            let (phase, detail) = if !active_tools.is_empty() {
                                let statuses = status_dir_for_hb
                                    .as_deref()
                                    .map(aether_exec::read_exec_statuses)
                                    .unwrap_or_default();
                                let now_ms = aether_exec::unix_ms_now();
                                if let Some(rec) = statuses.first() {
                                    let out_age = match rec.last_output_unix_ms {
                                        Some(at) => format!("last output {}s ago", now_ms.saturating_sub(at) / 1000),
                                        None => "no output yet".to_string(),
                                    };
                                    let p = format!("exec:{}", rec.phase.as_str());
                                    let d = format!("{out_age} turns={turns}");
                                    eprintln!("[aether] heartbeat phase={p} elapsed={wall_s}s ({out_age}) turns={turns}");
                                    (p, d)
                                } else if let Some((name, cmd, t0)) = active_tools.values().next() {
                                    let p = format!("tool:{name}");
                                    let d = format!("running={}s {cmd}", t0.elapsed().as_secs());
                                    eprintln!("[aether] heartbeat phase={p} running={}s elapsed={wall_s}s: {cmd}", t0.elapsed().as_secs());
                                    (p, d)
                                } else {
                                    ("streaming".to_string(), format!("turns={turns} ctx={latest_ctx}"))
                                }
                            } else {
                                let d = format!("turns={turns} ctx={latest_ctx}");
                                eprintln!("[aether] heartbeat phase=streaming elapsed={wall_s}s {d}");
                                ("streaming".to_string(), d)
                            };
                            if let Some(sink) = &sink_for_printer {
                                sink.emit(&SubstrateEvent::Heartbeat {
                                    engine: "run".into(),
                                    phase,
                                    elapsed_s: wall_s,
                                    detail,
                                    ts_ms: substrate::now_ms(),
                                });
                            }
                            last_stderr = std::time::Instant::now();
                        }
                    }
                }
            });

            let cfg = AgentConfig {
                provider,
                model: resolved_model,
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: max_turns.0,
                max_tokens: max_tokens.0,
                reasoning_effort,
                service_tier,
                stream_idle_timeout_s: Some(stream_idle_timeout.0),
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: Some(80_000),
                compaction: CompactionPolicy::default(),
            };
            let res = agent
                .run_turn_with_media(&cfg, &effective_prompt, attachments.blocks, Some(tx))
                .await;
            let _ = printer_handle.await;
            drop(exec_status_dir);
            let _ = std::io::stdout().flush();
            if let Some(sink) = &event_sink {
                sink.emit(&SubstrateEvent::SessionEnd {
                    engine: "run".into(),
                    ok: res.is_ok(),
                    turns: agent.meter().turns,
                    wall_s: run_started.elapsed().as_secs_f64(),
                    error: res.as_ref().err().cloned(),
                    ts_ms: substrate::now_ms(),
                });
            }
            let final_text = res?;
            if json {
                let m = agent.meter();
                let u = m.cumulative;
                let summary = serde_json::json!({
                    "session_id": sid,
                    "final_text": final_text,
                    "turns": m.turns,
                    "effort_mode": effort_mode.as_str(),
                    "gearshift_counts": agent.gearshift_counts(),
                    "route_counts": agent.route_counts(),
                    "branch_collapses": agent.branch_collapses(),
                    "contract_intercepts": agent.contract_intercepts(),
                    "done_check_receipts": agent.done_check_receipts(),
                    "usage": {
                        "input_tokens": u.input_tokens,
                        "output_tokens": u.output_tokens,
                        "cache_read_tokens": u.cache_read_tokens,
                        "cache_write_tokens": u.cache_write_tokens
                    },
                    "wall_s": m.elapsed_secs(),
                    "max_rss_bytes": current_rss_bytes(),
                    "cost_usd": m.estimated_cost_usd()
                });
                println!("{summary}");
            } else {
                println!();
            }
            let _ = std::io::stdout().flush();
        }
        Commands::Doctor => {
            run_doctor(&paths, &pool);
        }
        Commands::Setup => {
            run_setup(&paths, &specs, &auth_http, &pool).await?;
        }
        Commands::InspectPrompt
        | Commands::Bench
        | Commands::Driver { .. }
        | Commands::McpTools { .. }
        | Commands::Mcp { .. }
        | Commands::WrapClaude { .. }
        | Commands::ApplyPatch { .. }
        | Commands::Note { .. }
        | Commands::Bg { .. }
        | Commands::ReceiptService { .. } => {}
    }
    Ok(())
}

struct OAuthOutcome {
    token: TokenSet,
    issued_client_id: Option<String>,
}

async fn perform_oauth_login(
    spec: &ProviderAuthSpec,
    vault_dir: &std::path::Path,
    auth_http: &reqwest::Client,
    callback_path: &str,
    no_browser: bool,
) -> Result<OAuthOutcome, String> {
    let server = LoopbackServer::bind(callback_path)
        .await
        .map_err(|e| e.to_string())?;
    let redirect_uri = server.redirect_uri.clone();
    let vault_for_host = CredentialVault::new(vault_dir);
    let host_id = vault_for_host
        .load_or_create_host_id()
        .map_err(|e| e.to_string())?;
    let pkce = PkcePair::generate();
    let url = build_authorize_url(spec, &pkce, &redirect_uri, Some(&host_id))
        .map_err(|e| e.to_string())?;
    println!("Open this URL to authenticate:\n{url}");
    if !no_browser {
        try_open_browser(url.as_str());
    }
    let expected_state = if spec.id == "openrouter" {
        ""
    } else {
        pkce.state.as_str()
    };
    let cb = server
        .wait_for_code(expected_state)
        .await
        .map_err(|e| e.to_string())?;
    if spec.client_id.as_deref() == Some("dynamic_agent_client")
        && cb.issued_client_id.is_none()
    {
        return Err("OAuth callback did not return issued client_id for dynamic_agent_client registration".into());
    }
    let token = exchange_code(
        auth_http,
        spec,
        &cb.code,
        &pkce.code_verifier,
        &redirect_uri,
        cb.issued_client_id.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(OAuthOutcome {
        token,
        issued_client_id: cb.issued_client_id,
    })
}

fn executable_suffixes() -> Vec<String> {
    #[cfg(windows)]
    {
        let raw = std::env::var("PATHEXT").unwrap_or_default();
        let mut exts: Vec<String> = raw
            .split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect();
        if exts.is_empty() {
            exts = [".EXE", ".CMD", ".BAT", ".COM"]
                .iter()
                .map(|e| e.to_string())
                .collect();
        }
        exts
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn resolve_in_dirs(
    bin: &str,
    dirs: &[std::path::PathBuf],
    suffixes: &[String],
) -> Option<std::path::PathBuf> {
    let lower = bin.to_ascii_lowercase();
    let literal_ok = suffixes.is_empty()
        || suffixes
            .iter()
            .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()));
    dirs.iter().find_map(|dir| {
        let literal = literal_ok.then(|| dir.join(bin));
        literal
            .into_iter()
            .chain(suffixes.iter().map(|ext| dir.join(format!("{bin}{ext}"))))
            .find(|candidate| candidate.is_file())
    })
}

pub(crate) fn resolve_in_path(bin: &str) -> Option<std::path::PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let dirs: Vec<std::path::PathBuf> = std::env::split_paths(&paths).collect();
    resolve_in_dirs(bin, &dirs, &executable_suffixes())
}

fn find_in_path(bin: &str) -> bool {
    if resolve_in_path(bin).is_some() {
        return true;
    }
    cfg!(windows) && bin == "python3" && resolve_in_path("python").is_some()
}

fn host_shell_doctor_line(ui: &Ui, probe: &aether_exec::HostShellProbe) -> String {
    let path = probe.path.as_deref().unwrap_or("");
    match probe.kind {
        "posix_sh" => format!("{} POSIX sh found: {path}", ui.ok_badge()),
        "cmd" => format!(
            "{} POSIX `sh.exe` not found; shell tool falls back to cmd.exe ({path}) and ReadOnly is refused (install Git for Windows or set AETHER_SHELL to an absolute sh.exe path)",
            ui.warn_badge()
        ),
        _ => format!(
            "{} No usable host shell found (install Git for Windows or set AETHER_SHELL to an absolute sh.exe path)",
            ui.fail_badge()
        ),
    }
}

fn run_doctor(paths: &AppPaths, pool: &AccountPool) {
    let ui = Ui::detect();
    println!("AETHER v{} diagnostic report", env!("CARGO_PKG_VERSION"));
    println!("Config providers.toml : {}", paths.providers_toml.display());
    println!("Vault directory       : {}", paths.vault_dir.display());

    let vault_file = paths.vault_dir.join("vault.enc.json");
    if vault_file.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&vault_file)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            if mode == 0o600 {
                println!("{} Vault file encrypted (mode 0600)", ui.ok_badge());
            } else {
                println!("{} Vault file permissions {:o} (expected 600)", ui.fail_badge(), mode);
            }
        }
        #[cfg(windows)]
        println!(
            "{} Vault file present (access relies on the user profile ACL; no POSIX mode bits)",
            ui.ok_badge()
        );
    } else {
        println!("{} Vault not initialized yet (run `aether setup`)", ui.warn_badge());
    }

    #[cfg(windows)]
    println!(
        "{} Vault protection: user profile ACL on %LOCALAPPDATA%\\aether\\vault ({})",
        ui.warn_badge(),
        paths.vault_dir.display()
    );

    let accounts = pool.list_status();
    if accounts.is_empty() {
        println!("{} No provider accounts connected", ui.warn_badge());
    } else {
        println!("{} Connected accounts: {}", ui.ok_badge(), accounts.len());
        for s in accounts {
            println!(
                "     - {} | provider={} | method={:?} | cooldown={}s | expires_in={}",
                s.id,
                s.provider,
                s.method,
                s.cooldown_remaining_s,
                format_expiry_status(s.expires_in_s, &s.method)
            );
        }
    }

    #[cfg(windows)]
    {
        println!(
            "{} Sandbox: none (PolicyGate static filter only; no OS sandbox on Windows)",
            ui.warn_badge()
        );
        println!(
            "{} Process isolation: Job Object lifetime isolation (kill-on-close; not a sandbox)",
            ui.ok_badge()
        );
    }

    #[cfg(not(windows))]
    {
        if aether_exec::macos_seatbelt_available() {
            println!("{} Sandbox: macOS Seatbelt available", ui.ok_badge());
        } else {
            println!("{} Sandbox: PolicyGate active (OS Seatbelt unavailable)", ui.warn_badge());
        }
    }

    println!("{}", host_shell_doctor_line(&ui, &aether_exec::probe_host_shell()));

    for tool in ["git", "cargo", "go", "python3", "node"] {
        if find_in_path(tool) {
            println!("{} Toolchain `{tool}` found in PATH", ui.ok_badge());
        } else {
            println!("{} Toolchain `{tool}` missing from PATH", ui.warn_badge());
        }
    }
}

async fn run_setup(
    paths: &AppPaths,
    specs: &std::collections::HashMap<String, ProviderAuthSpec>,
    auth_http: &reqwest::Client,
    pool: &AccountPool,
) -> Result<(), String> {
    let ui = Ui::detect();
    ui.print_banner(env!("CARGO_PKG_VERSION"), "setup", "interactive");
    let existing = pool.list_status();
    println!("Current accounts: {}", existing.len());
    println!("\nChoose a provider to connect:");
    println!("  [1] OpenAI ChatGPT Plus/Pro OAuth (Sign in with ChatGPT - no API key needed)");
    println!("  [2] OpenRouter OAuth");
    println!("  [3] API Key (openai / anthropic / google / openrouter)");
    println!("  [4] Local Ollama info (http://127.0.0.1:11434/v1)");
    println!("  [q] Quit");
    print!("\nSelection [1]: ");
    let _ = std::io::stdout().flush();

    let mut choice = String::new();
    std::io::stdin()
        .read_line(&mut choice)
        .map_err(|e| e.to_string())?;
    let trimmed = choice.trim();
    let sel = if trimmed.is_empty() { "1" } else { trimmed };

    match sel {
        "q" | "Q" => return Ok(()),
        "1" | "2" => {
            let provider = if sel == "1" { "openai" } else { "openrouter" };
            let spec = specs
                .get(provider)
                .ok_or_else(|| format!("unknown provider: {provider}"))?;
            let out = perform_oauth_login(spec, &paths.vault_dir, auth_http, "/callback", false).await?;
            let id = format!("{provider}-{}", &Uuid::new_v4().simple().to_string()[..6]);
            pool.add_or_update(AccountRecord {
                id: id.clone(),
                provider: provider.to_string(),
                label: "default".to_string(),
                method: AuthMethod::OAuthPkce,
                token: Some(out.token),
                external_cmd: None,
                model_override: None,
                oauth_client_id: out.issued_client_id,
            })
            .map_err(|e| e.to_string())?;
            println!("{} Saved {provider} OAuth account: {id}", ui.ok_badge());
            println!("Try: aether run --provider {provider} \"Inspect this repo and report status\"");
        }
        "3" => {
            print!("Provider (openai / anthropic / google / openrouter) [openai]: ");
            let _ = std::io::stdout().flush();
            let mut pbuf = String::new();
            std::io::stdin()
                .read_line(&mut pbuf)
                .map_err(|e| e.to_string())?;
            let provider = if pbuf.trim().is_empty() {
                "openai".to_string()
            } else {
                pbuf.trim().to_string()
            };
            if !specs.contains_key(&provider) {
                return Err(format!("unknown provider: {provider}"));
            }
            print!("Paste API key for {provider}: ");
            let _ = std::io::stdout().flush();
            let mut kbuf = String::new();
            std::io::stdin()
                .read_line(&mut kbuf)
                .map_err(|e| e.to_string())?;
            let key_val = kbuf.trim().to_string();
            if key_val.is_empty() {
                return Err("empty API key".into());
            }
            let id = format!("{provider}-{}", &Uuid::new_v4().simple().to_string()[..6]);
            pool.add_or_update(AccountRecord {
                id: id.clone(),
                provider: provider.clone(),
                label: "default".to_string(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: key_val,
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .map_err(|e| e.to_string())?;
            println!("{} Saved API key account: {id}", ui.ok_badge());
        }
        "4" => {
            println!("Ollama runs locally with zero auth. Run:");
            println!("  printf '%s' 'ollama' | aether auth add-key --provider ollama --key-stdin");
            println!("  aether run --provider ollama \"Hello\"");
        }
        other => return Err(format!("invalid setup option: {other}")),
    }
    Ok(())
}

fn try_open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
}

pub(crate) struct MediaAttachments {
    pub(crate) blocks: Vec<(String, String)>,
    pub(crate) notes: Vec<String>,
}

fn probe_video_duration_secs(path: &std::path::Path) -> f64 {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            &path.to_string_lossy(),
        ])
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            if let Ok(sec) = String::from_utf8_lossy(&o.stdout).trim().parse::<f64>() {
                if sec.is_finite() && sec > 0.0 {
                    return sec;
                }
            }
        }
    }
    10.0
}

fn compress_video_skydive_grid(path: &std::path::Path) -> Result<(String, usize, f64), String> {
    let duration_s = probe_video_duration_secs(path);
    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let delta_pattern = tmp.path().join("delta_%04d.png");
    let delta_out = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-i",
            &path.to_string_lossy(),
            "-vf",
            "fps=2,mpdecimate=hi=64*12:lo=64*5:frac=0.15",
            "-fps_mode",
            "vfr",
            &delta_pattern.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("spawn ffmpeg for delta dedup: {e}"))?;
    if !delta_out.status.success() {
        let err = String::from_utf8_lossy(&delta_out.stderr);
        return Err(format!("ffmpeg delta dedup failed: {}", err.trim()));
    }

    let mut deltas: Vec<PathBuf> = std::fs::read_dir(tmp.path())
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with("delta_") && n.ends_with(".png"))
                .unwrap_or(false)
        })
        .collect();
    deltas.sort();
    let delta_count = deltas.len();

    let grid_path = tmp.path().join("grid.jpg");
    if delta_count == 0 {
        let sample_fps = (9.0 / duration_s.max(0.5)).clamp(0.1, 30.0);
        let vf = format!(
            "fps={sample_fps:.4},scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2:color=0x0b1020,tile=3x3:padding=6:margin=6:color=0x1e293b"
        );
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                &path.to_string_lossy(),
                "-vf",
                &vf,
                "-frames:v",
                "1",
                "-q:v",
                "3",
                &grid_path.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("spawn ffmpeg fallback grid: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("ffmpeg fallback failed: {}", err.trim()));
        }
    } else {
        let picked: Vec<PathBuf> = if delta_count <= 9 {
            deltas
        } else {
            (0..9)
                .map(|i| deltas[(i * (delta_count - 1)) / 8].clone())
                .collect()
        };
        for (idx, src) in picked.iter().enumerate() {
            let dst = tmp.path().join(format!("pick_{idx:02}.png"));
            std::fs::copy(src, &dst).map_err(|e| format!("copy delta frame: {e}"))?;
        }
        let cols = picked.len().clamp(1, 3);
        let rows = picked.len().div_ceil(cols).clamp(1, 3);
        let tile_vf = format!(
            "scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2:color=0x0b1020,tile={cols}x{rows}:padding=6:margin=6:color=0x1e293b"
        );
        let pick_pattern = tmp.path().join("pick_%02d.png");
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                &pick_pattern.to_string_lossy(),
                "-vf",
                &tile_vf,
                "-frames:v",
                "1",
                "-q:v",
                "3",
                &grid_path.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("spawn ffmpeg tile grid: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("ffmpeg tile grid failed: {}", err.trim()));
        }
    }

    let bytes = std::fs::read(&grid_path).map_err(|e| format!("read temporal delta grid: {e}"))?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(bytes),
        delta_count.max(1),
        duration_s,
    ))
}

pub(crate) fn load_media_attachments(
    paths: &[PathBuf],
    provider: &str,
) -> Result<MediaAttachments, String> {
    let mut media = Vec::new();
    let mut notes = Vec::new();
    for path in paths {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "gif" => {
                let raw_mime = match ext.as_str() {
                    "jpg" | "jpeg" => "image/jpeg",
                    "webp" => "image/webp",
                    "gif" => "image/gif",
                    _ => "image/png",
                };
                let (mime, bytes) = compress_image_if_needed(path, raw_mime)?;
                media.push((
                    mime,
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                ));
            }
            "mp4" | "mov" | "webm" | "mkv" => {
                let meta = std::fs::metadata(path)
                    .map_err(|e| format!("stat attachment {}: {e}", path.display()))?;
                if provider == "google" && meta.len() <= 18 * 1024 * 1024 {
                    let mime = match ext.as_str() {
                        "mov" => "video/quicktime",
                        "webm" => "video/webm",
                        _ => "video/mp4",
                    };
                    let bytes = std::fs::read(path)
                        .map_err(|e| format!("read video {}: {e}", path.display()))?;
                    media.push((
                        mime.to_string(),
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                    ));
                } else {
                    let (b64, delta_count, duration_s) = compress_video_skydive_grid(path)?;
                    media.push(("image/jpeg".to_string(), b64));
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("video");
                    notes.push(format!(
                        "[attached video {name}: {duration_s:.1}s -> Skydive delta-dedup ({delta_count} unique visual states) packed into 1 single temporal delta grid (left-to-right, top-to-bottom); use ffmpeg -ss <t> via sh for full-res zoom if needed]"
                    ));
                }
            }
            _ => {
                return Err(format!("unsupported attachment extension: {}", path.display()));
            }
        }
    }
    Ok(MediaAttachments {
        blocks: media,
        notes,
    })
}

fn compress_image_if_needed(path: &std::path::Path, raw_mime: &str) -> Result<(String, Vec<u8>), String> {
    const TARGET_BYTES: usize = 1024 * 1024;
    const HARD_LIMIT_BYTES: usize = 4 * 1024 * 1024;
    let bytes = std::fs::read(path)
        .map_err(|e| format!("read attachment {}: {e}", path.display()))?;
    if bytes.len() <= TARGET_BYTES {
        return Ok((raw_mime.to_string(), bytes));
    }

    if let Ok(tmp) = tempfile::tempdir() {
        let dst = tmp.path().join("compressed.jpg");
        #[cfg(target_os = "macos")]
        {
            if let Ok(out) = std::process::Command::new("sips")
                .args([
                    "-Z",
                    "2048",
                    "-s",
                    "format",
                    "jpeg",
                    "-s",
                    "formatOptions",
                    "82",
                    &path.to_string_lossy(),
                    "--out",
                    &dst.to_string_lossy(),
                ])
                .output()
            {
                if out.status.success() {
                    if let Ok(cbytes) = std::fs::read(&dst) {
                        if !cbytes.is_empty() && cbytes.len() <= HARD_LIMIT_BYTES && cbytes.len() < bytes.len() {
                            return Ok(("image/jpeg".to_string(), cbytes));
                        }
                    }
                }
            }
        }
        if let Ok(out) = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                &path.to_string_lossy(),
                "-vf",
                "scale='min(2048,iw)':-2",
                "-q:v",
                "4",
                &dst.to_string_lossy(),
            ])
            .output()
        {
            if out.status.success() {
                if let Ok(cbytes) = std::fs::read(&dst) {
                    if !cbytes.is_empty() && cbytes.len() <= HARD_LIMIT_BYTES && cbytes.len() < bytes.len() {
                        return Ok(("image/jpeg".to_string(), cbytes));
                    }
                }
            }
        }
    }

    if bytes.len() <= HARD_LIMIT_BYTES {
        return Ok((raw_mime.to_string(), bytes));
    }
    Err(format!(
        "image attachment {} exceeds 4MB limit and could not be compressed",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_auth::WireKind;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn doctor_reports_probed_host_shell_instead_of_path_only_lookup() {
        let ui = Ui { color: false };
        let probe = |kind: &'static str, path: Option<&str>| aether_exec::HostShellProbe {
            kind,
            path: path.map(str::to_string),
            readonly_supported: kind == "posix_sh",
        };
        let git = r"C:\Program Files\Git\bin\sh.exe";
        assert_eq!(
            host_shell_doctor_line(&ui, &probe("posix_sh", Some(git))),
            format!("[OK] POSIX sh found: {git}")
        );
        let cmd = host_shell_doctor_line(&ui, &probe("cmd", Some(r"C:\Windows\System32\cmd.exe")));
        assert!(cmd.starts_with("[WARN]") && cmd.contains("cmd.exe") && cmd.contains("AETHER_SHELL"), "{cmd}");
        let none = host_shell_doctor_line(&ui, &probe("unavailable", None));
        assert!(none.starts_with("[FAIL]") && none.contains("Git for Windows"), "{none}");
    }

    #[test]
    fn resolve_in_dirs_honours_pathext_style_suffixes_and_skips_extensionless_shims() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("claude"), "#!/bin/sh").unwrap();
        std::fs::write(dir.path().join("claude.cmd"), "@echo off").unwrap();
        let dirs = vec![dir.path().to_path_buf()];
        let suffixes = vec![".exe".to_string(), ".cmd".to_string()];
        let found = resolve_in_dirs("claude", &dirs, &suffixes).unwrap();
        assert_eq!(found.file_name().unwrap(), "claude.cmd");
        let literal = resolve_in_dirs("claude.cmd", &dirs, &suffixes).unwrap();
        assert_eq!(literal.file_name().unwrap(), "claude.cmd");
        assert!(resolve_in_dirs("missing", &dirs, &suffixes).is_none());
    }

    #[test]
    fn resolve_in_dirs_without_suffixes_matches_the_literal_name_only() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("tool"), "x").unwrap();
        std::fs::write(dir.path().join("other.exe"), "x").unwrap();
        let dirs = vec![dir.path().to_path_buf()];
        assert!(resolve_in_dirs("tool", &dirs, &[]).is_some());
        assert!(resolve_in_dirs("other", &dirs, &[]).is_none());
    }

    #[test]
    fn resolve_in_dirs_prefers_earlier_dirs_and_earlier_suffixes() {
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        std::fs::write(first.path().join("t.bat"), "x").unwrap();
        std::fs::write(second.path().join("t.exe"), "x").unwrap();
        std::fs::write(second.path().join("t.bat"), "x").unwrap();
        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let suffixes = vec![".exe".to_string(), ".bat".to_string()];
        let found = resolve_in_dirs("t", &dirs, &suffixes).unwrap();
        assert_eq!(found, first.path().join("t.bat"));
        let only_second = vec![second.path().to_path_buf()];
        let found = resolve_in_dirs("t", &only_second, &suffixes).unwrap();
        assert_eq!(found, second.path().join("t.exe"));
    }

    #[test]
    fn apply_patch_stem_match_is_case_insensitive_and_extension_agnostic() {
        for name in ["apply_patch", "apply_patch.exe", "APPLY_PATCH.EXE"] {
            let stem = std::path::Path::new(name)
                .file_stem()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("apply_patch"));
            assert_eq!(stem, Some(true), "{name}");
        }
        let other = std::path::Path::new("aether.exe")
            .file_stem()
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case("apply_patch"));
        assert_eq!(other, Some(false));
    }

    #[tokio::test]
    async fn end_to_end_agent_loop_runs_anthropic_tools_checkpoint_and_rewind() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let turn_num = Arc::new(AtomicUsize::new(0));
        let turn_srv = turn_num.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = turn_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 16384];
                let _ = sock.read(&mut buf).await;

                let sse = match n {
                    0 => concat!(
                        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":50}}}\n\n",
                        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_cp\",\"name\":\"ctx\"}}\n\n",
                        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"op\\\":\\\"checkpoint\\\",\\\"label\\\":\\\"base\\\"}\"}}\n\n",
                        "event: content_block_stop\ndata: {\"index\":0}\n\n",
                        "event: content_block_start\ndata: {\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_wr\",\"name\":\"patch\"}}\n\n",
                        "event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"hello.txt\\\",\\\"content\\\":\\\"world\\\\n\\\"}\"}}\n\n",
                        "event: content_block_stop\ndata: {\"index\":1}\n\n",
                        "event: message_delta\ndata: {\"usage\":{\"output_tokens\":25}}\n\n",
                        "event: message_stop\ndata: {}\n\n"
                    ),
                    1 => concat!(
                        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":150,\"cache_creation_input_tokens\":0}}}\n\n",
                        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_sh\",\"name\":\"sh\"}}\n\n",
                        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"cat hello.txt\\\"}\"}}\n\n",
                        "event: content_block_stop\ndata: {\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"usage\":{\"output_tokens\":12}}\n\n",
                        "event: message_stop\ndata: {}\n\n"
                    ),
                    _ => concat!(
                        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":15,\"cache_read_input_tokens\":170,\"cache_creation_input_tokens\":0}}}\n\n",
                        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Verified hello.txt = world\"}}\n\n",
                        "event: content_block_stop\ndata: {\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"usage\":{\"output_tokens\":10}}\n\n",
                        "event: message_stop\ndata: {}\n\n"
                    ),
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                if n >= 2 {
                    break;
                }
            }
        });

        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let mut specs = ProviderAuthSpec::builtin_registry();
        let ant = specs.get_mut("anthropic").unwrap();
        ant.wire = WireKind::AnthropicMessages;
        ant.base_url = format!("http://{addr}/v1");

        let vault = CredentialVault::new(dir.path().join("vault"));
        vault
            .upsert_account(AccountRecord {
                id: "ant-1".into(),
                provider: "anthropic".into(),
                label: "test".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "sk-ant-test".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: None,
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool));

        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(dir.path().join("sessions"), "e2e").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(dir.path().join("rec.jsonl")).unwrap();
        let state = TaskState::new("e2e", "write hello");
        let id = AttemptIdentity::new("e2e", "r1", "t1");
        let ctx = Arc::new(ExecContext::new(
            &ws,
            SandboxPolicy::WorkspaceWrite,
            SandboxConfig::None,
            HookRunner::disabled(),
            blobs,
            tree,
            ledger,
            state,
            id.attempt_id.clone(),
        ));

        let state_path = dir.path().join("e2e.task.json");
        let mut agent = AgentLoop::new(wire, ctx.clone(), id, Some(state_path.clone()));
        let answer = agent
            .run_turn(
                &AgentConfig {
                    provider: "anthropic".into(),
                    model: "claude-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: Some(10),
                    max_tokens: Some(512),
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "create hello.txt and check it",
                None,
            )
            .await
            .unwrap();

        assert_eq!(answer, "Verified hello.txt = world");
        assert_eq!(std::fs::read_to_string(ws.join("hello.txt")).unwrap(), "world\n");
        assert_eq!(agent.meter().turns, 3);
        assert!(agent.meter().cache_hit_ratio() > 0.65);
        assert!(ctx.task_state.lock().unwrap().changed_files.contains_key("hello.txt"));
        assert!(state_path.exists());
    }

    #[tokio::test]
    async fn rpc_serve_handles_initialize_session_and_turn_over_piped_stdio() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let sse = concat!(
                "event: response.output_text.delta\ndata: {\"delta\":\"RPC OK\"}\n\n",
                "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":40}}}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dir = tempdir().unwrap();
        let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
        let mut specs: HashMap<String, ProviderAuthSpec> = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = WireKind::OpenAiResponses;
        oai.base_url = format!("http://{addr}/v1");

        let vault = CredentialVault::new(&paths.vault_dir);
        vault
            .upsert_account(AccountRecord {
                id: "oai-1".into(),
                provider: "openai".into(),
                label: "test".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "sk-oai-test".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: None,
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool.clone()));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(
                srv_r,
                srv_w,
                paths,
                pool,
                wire,
                dir.path().to_path_buf(),
                SandboxConfig::None,
                false,
            )
            .await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        let mut pre_reqs = Vec::new();
        pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n");
        pre_reqs.extend_from_slice(b"\xff\xff\n");
        pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{}}\n");
        pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"../evil\"}}\n");
        pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/create\",\"params\":{\"session_id\":\"rpc-s1\",\"goal\":\"check rpc\"}}\n");
        pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-s1\",\"prompt\":\"ping\",\"provider\":\"openai\"}}\n");
        cli_w.write_all(&pre_reqs).await.unwrap();

        let mut responses = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id").is_some() {
                let done = v.get("id") == Some(&json!(4));
                responses.push(v);
                if done {
                    break;
                }
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"task/state\",\"params\":{\"session_id\":\"rpc-s1\"}}\n").await.unwrap();
        let r5: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        responses.push(r5);

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let r6: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        responses.push(r6);
        srv_handle.await.unwrap().unwrap();

        assert_eq!(responses.len(), 7);
        assert_eq!(responses[0]["result"]["protocol"], "ndjson-rpc-2.0");
        assert_eq!(responses[1]["error"]["code"], -32700);
        assert_eq!(responses[2]["error"]["code"], -32602);
        assert_eq!(responses[3]["result"]["session_id"], "rpc-s1");
        assert_eq!(responses[4]["result"]["final_text"], json!("RPC OK"));
        assert!(responses[5]["result"]["handoff_capsule"]
            .as_str()
            .unwrap()
            .contains("check rpc"));
        assert_eq!(responses[6]["result"]["ok"], json!(true));
    }

    fn setup_rpc_test_env(
        base_url: String,
        wire_kind: WireKind,
    ) -> (tempfile::TempDir, AppPaths, Arc<AccountPool>, Arc<WireClient>) {
        let dir = tempdir().unwrap();
        let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
        let mut specs: HashMap<String, ProviderAuthSpec> = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = wire_kind;
        oai.base_url = base_url;

        let vault = CredentialVault::new(&paths.vault_dir);
        vault
            .upsert_account(AccountRecord {
                id: "oai-1".into(),
                provider: "openai".into(),
                label: "test".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "sk-oai-test".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: None,
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool.clone()));
        (dir, paths, pool, wire)
    }

    async fn read_http_body(sock: &mut tokio::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut expected_len = None;
        let mut header_end = None;
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdrs = String::from_utf8_lossy(&raw[..pos + 4]);
                    for line in hdrs.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                expected_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                }
            }
            if let (Some(he), Some(len)) = (header_end, expected_len) {
                if raw.len() >= he + len {
                    return String::from_utf8_lossy(&raw[he..he + len]).into_owned();
                }
            }
        }
        String::new()
    }

    #[tokio::test]
    async fn rpc_contract_propagates_system_prompt_effort_tool_args_and_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let cap_srv = captured.clone();

        tokio::spawn(async move {
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_http_body(&mut sock).await;
                let parsed: Value = serde_json::from_str(&body).unwrap();
                cap_srv.lock().unwrap().push(parsed);
                let sse = if step == 0 {
                    concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"patch\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"delta\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"note.txt\\\",\\\"content\\\":\\\"hi\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_1\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":120,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":60}}}}\n\n"
                    )
                } else {
                    concat!(
                        "event: response.output_text.delta\ndata: {\"delta\":\"Wrote note\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":160,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":100}}}}\n\n"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);

        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });

        let mut lines = tokio::io::BufReader::new(cli_r).lines();
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
        let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init["result"]["capabilities"]["system_prompt"], json!(true));
        assert_eq!(init["result"]["capabilities"]["turn_cancel"], json!(true));
        assert_eq!(init["result"]["capabilities"]["interactive_approval"], json!(true));
        assert_eq!(init["result"]["capabilities"]["external_mcp"], json!(false));

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-contract\",\"system_prompt\":\"CUSTOM_PERSONA_TOKEN\",\"sandbox_policy\":\"workspace_write\"}}\n").await.unwrap();
        let created: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(created["result"]["session_id"], "s-contract");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-contract\",\"prompt\":\"do it\",\"provider\":\"openai\",\"effort\":\"high\",\"max_tokens\":2048}}\n").await.unwrap();
        let mut saw_tool_args = false;
        let mut saw_usage_update = false;
        let mut turn_resp = None;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("tool/start") {
                assert_eq!(v["params"]["session_id"], "s-contract");
                assert_eq!(v["params"]["arguments"]["path"], "note.txt");
                saw_tool_args = true;
            }
            if v.get("method").and_then(Value::as_str) == Some("usage/update") {
                assert_eq!(v["params"]["session_id"], "s-contract");
                assert!(v["params"]["context_tokens"].as_u64().unwrap_or(0) > 0);
                saw_usage_update = true;
            }
            if v.get("id") == Some(&json!(3)) {
                turn_resp = Some(v);
                break;
            }
        }
        assert!(saw_tool_args);
        assert!(saw_usage_update);
        let resp3 = turn_resp.unwrap();
        assert_eq!(resp3["result"]["final_text"], "Wrote note");
        assert_eq!(resp3["result"]["usage"]["output_tokens"], json!(30));

        {
            let reqs = captured.lock().unwrap();
            assert!(reqs[0]["instructions"].as_str().unwrap().contains("CUSTOM_PERSONA_TOKEN"));
            assert_eq!(reqs[0]["reasoning"]["effort"], "high");
            assert_eq!(reqs[0]["max_output_tokens"], json!(2048));
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rpc_turn_cancel_unblocks_and_recovers_cleanly_across_restart() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let c = calls_srv.fetch_add(1, Ordering::SeqCst);
                let _body = read_http_body(&mut sock).await;
                if c == 0 {
                    let sse = "event: response.output_text.delta\ndata: {\"delta\":\"partial\"}\n\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                } else {
                    let sse = concat!(
                        "event: response.output_text.delta\ndata: {\"delta\":\"RESUMED_OK\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":40,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":20}}}}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, srv_w) = tokio::io::split(server_io);
            let (cli_r, mut cli_w) = tokio::io::split(client_io);
            let (paths_c, pool_c, wire_c, ws_c) = (paths.clone(), pool.clone(), wire.clone(), ws.clone());
            let srv_handle = tokio::spawn(async move {
                rpc::serve_streams(srv_r, srv_w, paths_c, pool_c, wire_c, ws_c, SandboxConfig::None, false).await
            });
            let mut lines = tokio::io::BufReader::new(cli_r).lines();

            cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-cancel\"}}\n").await.unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();

            cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-cancel\",\"prompt\":\"hang\",\"provider\":\"openai\"}}\n").await.unwrap();
            while let Some(line) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("method").and_then(Value::as_str) == Some("turn/delta") {
                    break;
                }
            }

            cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/cancel\",\"params\":{\"session_id\":\"s-cancel\"}}\n").await.unwrap();
            let mut saw_cancel_ok = false;
            let mut saw_turn_cancelled = false;
            while let Some(line) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("id") == Some(&json!(3)) {
                    assert_eq!(v["result"]["cancelled"], json!(true));
                    saw_cancel_ok = true;
                }
                if v.get("id") == Some(&json!(2)) {
                    assert_eq!(v["error"]["code"], json!(-32004));
                    saw_turn_cancelled = true;
                }
                if saw_cancel_ok && saw_turn_cancelled {
                    break;
                }
            }
            cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();
            srv_handle.await.unwrap().unwrap();
        }

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle2 = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"task/state\",\"params\":{\"session_id\":\"s-cancel\"}}\n").await.unwrap();
        let st: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(st["result"]["state"]["task_id"], "s-cancel");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-cancel\",\"prompt\":\"continue\",\"provider\":\"openai\"}}\n").await.unwrap();
        let mut resumed_ok = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(11)) {
                assert_eq!(v["result"]["final_text"], "RESUMED_OK");
                resumed_ok = true;
                break;
            }
        }
        assert!(resumed_ok);
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rpc_turns_and_restarts_do_not_replay_stale_shell_results() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step_num = Arc::new(AtomicUsize::new(0));
        let step_srv = step_num.clone();

        tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_http_body(&mut sock).await;
                let parsed: Value = serde_json::from_str(&body).unwrap();
                let n = step_srv.fetch_add(1, Ordering::SeqCst);
                let sse = match n {
                    0 => concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"sh\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"delta\":\"{\\\"cmd\\\":\\\"cat counter.txt\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_1\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    ).to_string(),
                    1 => {
                        let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().trim().to_string();
                        format!(
                            "event: response.output_text.delta\ndata: {{\"delta\":\"T1:{out}\"}}\n\nevent: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{{\"cached_tokens\":0}}}}}}}}\n\n"
                        )
                    }
                    2 => concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"sh\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_2\",\"delta\":\"{\\\"cmd\\\":\\\"cat counter.txt\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_2\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    ).to_string(),
                    _ => {
                        let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().trim().to_string();
                        format!(
                            "event: response.output_text.delta\ndata: {{\"delta\":\"T2:{out}\"}}\n\nevent: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{{\"cached_tokens\":0}}}}}}}}\n\n"
                        )
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("counter.txt"), "v1\n").unwrap();

        for (turn_idx, expected) in [(1, "T1:v1"), (2, "T2:v2")] {
            if turn_idx == 2 {
                std::fs::write(ws.join("counter.txt"), "v2\n").unwrap();
            }
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, srv_w) = tokio::io::split(server_io);
            let (cli_r, mut cli_w) = tokio::io::split(client_io);
            let (paths_c, pool_c, wire_c, ws_c) =
                (paths.clone(), pool.clone(), wire.clone(), ws.clone());
            let srv_handle = tokio::spawn(async move {
                rpc::serve_streams(srv_r, srv_w, paths_c, pool_c, wire_c, ws_c, SandboxConfig::None, false).await
            });
            let mut lines = tokio::io::BufReader::new(cli_r).lines();

            let reqs = format!(
                "{}\n{}\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"session/create","params":{"session_id":"s-stale"}}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"turn/run","params":{"session_id":"s-stale","prompt":"read","provider":"openai"}}"#,
            );
            cli_w.write_all(reqs.as_bytes()).await.unwrap();
            while let Some(line) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("id") == Some(&json!(2)) {
                    assert_eq!(v["result"]["final_text"], expected);
                    break;
                }
            }
            cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
            let shut: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(shut["result"]["ok"], json!(true));
            srv_handle.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn rpc_interactive_approval_and_readonly_policy_enforce_decisions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step_num = Arc::new(AtomicUsize::new(0));
        let step_srv = step_num.clone();

        tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_http_body(&mut sock).await;
                let parsed: Value = serde_json::from_str(&body).unwrap();
                let n = step_srv.fetch_add(1, Ordering::SeqCst);
                let sse = match n {
                    0 => concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"patch\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"delta\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"blocked.txt\\\",\\\"content\\\":\\\"nope\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_1\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    ).to_string(),
                    1 => {
                        let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().to_string();
                        assert!(out.contains("approval denied"));
                        concat!(
                            "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"patch\"}}\n\n",
                            "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_2\",\"delta\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"allowed.txt\\\",\\\"content\\\":\\\"yes\\\"}\"}\n\n",
                            "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_2\"}\n\n",
                            "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                        ).to_string()
                    }
                    _ => {
                        let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().to_string();
                        assert!(out.contains("wrote allowed.txt"));
                        "event: response.output_text.delta\ndata: {\"delta\":\"APPROVAL_FLOW_OK\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n".to_string()
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let (paths_c, pool_c, wire_c, ws_c) = (paths.clone(), pool.clone(), wire.clone(), ws.clone());
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths_c, pool_c, wire_c, ws_c, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-ap\",\"require_approval\":true}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-ap\",\"prompt\":\"write\",\"provider\":\"openai\"}}\n").await.unwrap();
        let mut approval_count = 0usize;
        let mut turn_final = None;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("approval/request") {
                approval_count += 1;
                let aid = v["params"]["approval_id"].as_str().unwrap();
                let allow = approval_count == 2;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": 100 + approval_count,
                    "method": "approval/respond",
                    "params": { "approval_id": aid, "allow": allow, "reason": if allow { Value::Null } else { json!("no") } }
                });
                let mut msg = reply.to_string();
                msg.push('\n');
                cli_w.write_all(msg.as_bytes()).await.unwrap();
            }
            if v.get("id") == Some(&json!(2)) {
                turn_final = Some(v["result"]["final_text"].as_str().unwrap().to_string());
                break;
            }
        }
        assert_eq!(approval_count, 2);
        assert_eq!(turn_final.as_deref(), Some("APPROVAL_FLOW_OK"));
        assert!(!ws.join("blocked.txt").exists());
        assert_eq!(std::fs::read_to_string(ws.join("allowed.txt")).unwrap(), "yes");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-ro\",\"sandbox_policy\":\"read_only\"}}\n").await.unwrap();
        let ro_created: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(ro_created["result"]["sandbox_policy"], "read_only");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_turn_cancel_during_running_shell_kills_grandchild_and_prevents_marker() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step_num = Arc::new(AtomicUsize::new(0));
        let step_srv = step_num.clone();

        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_http_body(&mut sock).await;
                let parsed: Value = serde_json::from_str(&body).unwrap();
                let n = step_srv.fetch_add(1, Ordering::SeqCst);
                let sse = match n {
                    0 => concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_hang\",\"type\":\"function_call\",\"call_id\":\"c_hang\",\"name\":\"sh\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_hang\",\"delta\":\"{\\\"cmd\\\":\\\"(echo started > rpc_ready.txt; sleep 0.6; echo leaked > rpc_marker.txt) & wait\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_hang\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    ),
                    _ => {
                        let input = parsed["input"].as_array().unwrap();
                        assert!(input.iter().any(|item| item["type"] == "function_call" && item["call_id"] == "c_hang"));
                        assert!(input.iter().any(|item| item["type"] == "function_call_output" && item["call_id"] == "c_hang"));
                        "event: response.output_text.delta\ndata: {\"delta\":\"RECOVERED_AFTER_SHELL_CANCEL\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let ws_c = ws.clone();
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws_c, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-sh-cancel\"}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-sh-cancel\",\"prompt\":\"run long\",\"provider\":\"openai\"}}\n").await.unwrap();
        let ready = ws.join("rpc_ready.txt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !ready.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "rpc shell grandchild did not signal readiness");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/cancel\",\"params\":{\"session_id\":\"s-sh-cancel\"}}\n").await.unwrap();
        let mut saw_cancel_ok = false;
        let mut saw_turn_cancelled = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(3)) {
                assert_eq!(v["result"]["cancelled"], json!(true));
                assert_eq!(v["result"]["termination_confirmed"], json!(true));
                assert_eq!(
                    v["result"]["termination_scope"],
                    json!("direct_child_and_pinned_pgid")
                );
                assert_eq!(v["result"]["full_tree_verified"], json!(false));
                saw_cancel_ok = true;
            }
            if v.get("id") == Some(&json!(2)) {
                assert_eq!(v["error"]["code"], json!(-32004), "unexpected turn error: {v}");
                saw_turn_cancelled = true;
            }
            if saw_cancel_ok && saw_turn_cancelled {
                break;
            }
        }
        assert!(saw_cancel_ok && saw_turn_cancelled);

        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert!(!ws.join("rpc_marker.txt").exists(), "cancelled rpc shell grandchild wrote marker");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-sh-cancel\",\"prompt\":\"resume\",\"provider\":\"openai\"}}\n").await.unwrap();
        let mut recovered = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(4)) {
                assert_eq!(v["result"]["final_text"], "RECOVERED_AFTER_SHELL_CANCEL");
                recovered = true;
                break;
            }
        }
        assert!(recovered);

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[test]
    fn rpc_unconfirmed_cancel_maps_to_error_32005() {
        let msg = format!("{}process group still alive", crate::agent::TURN_CANCEL_UNCONFIRMED_PREFIX);
        assert_eq!(rpc::outcome_error_code(&msg), -32005);
        assert_eq!(rpc::outcome_error_code(crate::agent::TURN_CANCELLED_ERR), -32004);
        assert_eq!(rpc::outcome_error_code("other failure"), -32002);
    }

    async fn read_http_req_headers_and_body(sock: &mut tokio::net::TcpStream) -> (String, String) {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut expected_len = None;
        let mut header_end = None;
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdrs = String::from_utf8_lossy(&raw[..pos + 4]);
                    for line in hdrs.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                expected_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                }
            }
            if let (Some(he), Some(len)) = (header_end, expected_len) {
                if raw.len() >= he + len {
                    let hdrs = String::from_utf8_lossy(&raw[..he]).into_owned();
                    let body = String::from_utf8_lossy(&raw[he..he + len]).into_owned();
                    return (hdrs, body);
                }
            }
        }
        (String::new(), String::new())
    }

    #[tokio::test]
    async fn rpc_turn_steer_injects_between_steps_without_cancelling_and_preserves_order() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let cap_srv = captured.clone();

        tokio::spawn(async move {
            for step in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_http_body(&mut sock).await;
                let parsed: Value = serde_json::from_str(&body).unwrap();
                cap_srv.lock().unwrap().push(parsed);
                let sse = if step == 0 {
                    concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_s1\",\"type\":\"function_call\",\"call_id\":\"c_s1\",\"name\":\"sh\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_s1\",\"delta\":\"{\\\"cmd\\\":\\\"sleep 0.25 && echo TOOL_DONE\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_s1\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    )
                } else {
                    concat!(
                        "event: response.output_text.delta\ndata: {\"delta\":\"STEERED_FINAL\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
        let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init["result"]["capabilities"]["turn_steer"], json!(true));
        assert_eq!(init["result"]["capabilities"]["auto_compaction"], json!(true));

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-steer\"}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-steer\",\"prompt\":\"run sleep\",\"provider\":\"openai\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("tool/start") {
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/steer\",\"params\":{\"session_id\":\"s-steer\",\"text\":\"first steer note\"}}\n").await.unwrap();
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/steer\",\"params\":{\"session_id\":\"s-steer\",\"text\":\"second steer note\"}}\n").await.unwrap();

        let mut steer_acks = 0usize;
        let mut saw_steered_notif = false;
        let mut saw_tool_ok = false;
        let mut final_text = None;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(4)) || v.get("id") == Some(&json!(5)) {
                assert_eq!(v["result"]["queued"], json!(true));
                steer_acks += 1;
            }
            if v.get("method").and_then(Value::as_str) == Some("tool/end") {
                assert_eq!(v["params"]["is_error"], json!(false));
                assert!(v["params"]["output"].as_str().unwrap().contains("TOOL_DONE"));
                saw_tool_ok = true;
            }
            if v.get("method").and_then(Value::as_str) == Some("turn/steered") {
                assert_eq!(v["params"]["count"], json!(2));
                assert!(v["params"]["text"].as_str().unwrap().contains("first steer note\nsecond steer note"));
                saw_steered_notif = true;
            }
            if v.get("id") == Some(&json!(3)) {
                final_text = Some(v["result"]["final_text"].as_str().unwrap().to_string());
                break;
            }
        }
        assert_eq!(steer_acks, 2);
        assert!(saw_tool_ok);
        assert!(saw_steered_notif);
        assert_eq!(final_text.as_deref(), Some("STEERED_FINAL"));

        {
            let reqs = captured.lock().unwrap();
            let input2 = reqs[1]["input"].to_string();
            let p1 = input2.find("first steer note").expect("missing first steer");
            let p2 = input2.find("second steer note").expect("missing second steer");
            assert!(p1 < p2, "steer order not preserved");
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rpc_turn_steer_during_final_stream_continues_and_cancel_recovers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step_num = Arc::new(AtomicUsize::new(0));
        let step_srv = step_num.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let _ = read_http_body(&mut sock).await;
                let n = step_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let s1 = "event: response.output_text.delta\ndata: {\"delta\":\"part1\"}\n\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                        s1.len(),
                        s1
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    let s2 = "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":4,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n";
                    let chunk2 = format!("{:x}\r\n{}\r\n0\r\n\r\n", s2.len(), s2);
                    let _ = sock.write_all(chunk2.as_bytes()).await;
                } else if n == 1 {
                    let sse = "event: response.output_text.delta\ndata: {\"delta\":\"hang2\"}\n\n";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                } else {
                    let sse = concat!(
                        "event: response.output_text.delta\ndata: {\"delta\":\"AFTER_STEER_CANCEL\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-st-cancel\"}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-st-cancel\",\"prompt\":\"start\",\"provider\":\"openai\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("turn/delta") {
                break;
            }
        }
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/steer\",\"params\":{\"session_id\":\"s-st-cancel\",\"text\":\"redirect step\"}}\n").await.unwrap();
        let mut saw_step2 = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("turn/delta")
                && v["params"]["delta"] == "hang2"
            {
                saw_step2 = true;
                break;
            }
        }
        assert!(saw_step2);

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/cancel\",\"params\":{\"session_id\":\"s-st-cancel\"}}\n").await.unwrap();
        let mut cancel_done = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(2)) {
                assert_eq!(v["error"]["code"], json!(-32004));
                cancel_done = true;
            }
            if cancel_done && v.get("id") == Some(&json!(4)) {
                assert_eq!(v["result"]["cancelled"], json!(true));
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-st-cancel\",\"prompt\":\"finish\",\"provider\":\"openai\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(5)) {
                assert_eq!(v["result"]["final_text"], "AFTER_STEER_CANCEL");
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rpc_auto_compaction_triggers_and_preserves_tool_pairs_and_task_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let cap_srv = captured.clone();

        tokio::spawn(async move {
            for step in 0..7 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let body = read_http_body(&mut sock).await;
                let parsed: Value = serde_json::from_str(&body).unwrap();
                cap_srv.lock().unwrap().push(parsed);
                let sse = if step < 6 {
                    let big_cmd = format!("echo STEP_{step}_{}", "PADDING_DATA_".repeat(12));
                    format!(
                        concat!(
                            "event: response.output_item.added\ndata: {{\"item\":{{\"id\":\"fc_{0}\",\"type\":\"function_call\",\"call_id\":\"c_{0}\",\"name\":\"sh\"}}}}\n\n",
                            "event: response.function_call_arguments.delta\ndata: {{\"item_id\":\"fc_{0}\",\"delta\":\"{{\\\"cmd\\\":\\\"{1}\\\"}}\"}}\n\n",
                            "event: response.function_call_arguments.done\ndata: {{\"item_id\":\"fc_{0}\"}}\n\n",
                            "event: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":40,\"output_tokens\":10,\"input_tokens_details\":{{\"cached_tokens\":0}}}}}}}}\n\n"
                        ),
                        step, big_cmd
                    )
                } else {
                    concat!(
                        "event: response.output_text.delta\ndata: {\"delta\":\"COMPACTION_OK\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    )
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, paths, pool, wire) =
            setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-compact\",\"goal\":\"preserve compaction goal\"}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-compact\",\"prompt\":\"run multiple steps\",\"provider\":\"openai\",\"compaction_threshold_tokens\":350}}\n").await.unwrap();
        let mut saw_compacted = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("context/compacted") {
                assert!(
                    v["params"]["after_tokens"].as_u64().unwrap()
                        < v["params"]["before_tokens"].as_u64().unwrap()
                );
                saw_compacted = true;
            }
            if v.get("id") == Some(&json!(2)) {
                assert_eq!(v["result"]["final_text"], "COMPACTION_OK");
                break;
            }
        }
        assert!(saw_compacted, "expected context/compacted notification");

        {
            let reqs = captured.lock().unwrap();
            let last_input = reqs.last().unwrap()["input"].to_string();
            assert!(last_input.contains("[COMPACTED_CONTEXT]"));
            assert!(last_input.contains("preserve compaction goal"));
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rpc_media_attachment_and_auth_management_never_leak_secrets() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_hdrs = Arc::new(std::sync::Mutex::new(String::new()));
        let seen_body = Arc::new(std::sync::Mutex::new(String::new()));
        let h_srv = seen_hdrs.clone();
        let b_srv = seen_body.clone();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (hdrs, body) = read_http_req_headers_and_body(&mut sock).await;
            *h_srv.lock().unwrap() = hdrs;
            *b_srv.lock().unwrap() = body;
            let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"GOOGLE_MEDIA_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":5,\"cachedContentTokenCount\":0}}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dir = tempdir().unwrap();
        let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
        let mut specs = ProviderAuthSpec::builtin_registry();
        specs.get_mut("google").unwrap().base_url = format!("http://{addr}/v1beta");
        let vault = CredentialVault::new(&paths.vault_dir);
        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool.clone()));
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth/providers\",\"params\":{}}\n").await.unwrap();
        let prov_line = lines.next_line().await.unwrap().unwrap();
        let prov: Value = serde_json::from_str(&prov_line).unwrap();
        assert!(prov["result"].as_array().unwrap().iter().any(|p| p["id"] == "google"));

        let secret = "SECRET_GEMINI_KEY_XYZ";
        let add_req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"auth/add_key\",\"params\":{{\"provider\":\"google\",\"api_key\":\"{secret}\",\"label\":\"g-main\"}}}}\n"
        );
        cli_w.write_all(add_req.as_bytes()).await.unwrap();
        let add_line = lines.next_line().await.unwrap().unwrap();
        assert!(!add_line.contains(secret), "secret leaked in add_key response");
        let add_resp: Value = serde_json::from_str(&add_line).unwrap();
        let acct_id = add_resp["result"]["id"].as_str().unwrap().to_string();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"auth/status\",\"params\":{}}\n").await.unwrap();
        let st_line = lines.next_line().await.unwrap().unwrap();
        assert!(!st_line.contains(secret), "secret leaked in auth/status");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-media\",\"prompt\":\"bad\",\"provider\":\"google\",\"media\":[{\"mime_type\":\"image/svg+xml\",\"data_base64\":\"AAAA\"}]}}\n").await.unwrap();
        let bad_media: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(bad_media["error"]["code"], json!(-32602));

        let b64_png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nFAKEPNG");
        let media_req = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "turn/run",
            "params": {
                "session_id": "s-media",
                "prompt": "inspect png",
                "provider": "google",
                "media": [{ "mime_type": "image/png", "data_base64": b64_png }]
            }
        });
        let mut media_line = media_req.to_string();
        media_line.push('\n');
        cli_w.write_all(media_line.as_bytes()).await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(5)) {
                assert_eq!(v["result"]["final_text"], "GOOGLE_MEDIA_OK");
                break;
            }
        }
        assert!(seen_hdrs.lock().unwrap().to_ascii_lowercase().contains(&format!("x-goog-api-key: {}", secret.to_ascii_lowercase())));
        assert!(seen_body.lock().unwrap().contains("\"mimeType\":\"image/png\""));

        let rm_req = format!("{{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"auth/remove\",\"params\":{{\"id\":\"{acct_id}\"}}}}\n");
        cli_w.write_all(rm_req.as_bytes()).await.unwrap();
        let rm_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(rm_resp["result"]["removed"], json!(true));

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rpc_billing_mode_isolates_subscription_from_metered_api_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_auth = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = seen_auth.clone();

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (hdrs, _body) = read_http_req_headers_and_body(&mut sock).await;
                let auth_line = hdrs
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or_default()
                    .to_string();
                seen_srv.lock().unwrap().push(auth_line);
                let sse = "event: response.output_text.delta\ndata: {\"delta\":\"BILLING_OK\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dir = tempdir().unwrap();
        let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
        let mut specs = ProviderAuthSpec::builtin_registry();
        specs.get_mut("openai").unwrap().base_url = format!("http://{addr}/v1");
        let vault = CredentialVault::new(&paths.vault_dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        vault
            .upsert_account(AccountRecord {
                id: "openai-sub".into(),
                provider: "openai".into(),
                label: "chatgpt-sub".into(),
                method: AuthMethod::OAuthPkce,
                token: Some(TokenSet {
                    access_token: "SUB_TOKEN_ONLY".into(),
                    refresh_token: Some("SUB_REFRESH".into()),
                    expires_at_epoch_s: Some(now + 3600),
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: Some("dynamic_agent_client".into()),
            })
            .unwrap();
        vault
            .upsert_account(AccountRecord {
                id: "openai-key".into(),
                provider: "openai".into(),
                label: "metered-key".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "METERED_KEY_ONLY".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();
        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool.clone()));
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth/status\",\"params\":{}}\n").await.unwrap();
        let st_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let arr = st_resp["result"].as_array().unwrap();
        assert!(arr.iter().any(|a| a["id"] == "openai-sub" && a["billing_class"] == "subscription"));
        assert!(arr.iter().any(|a| a["id"] == "openai-key" && a["billing_class"] == "metered"));

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"ambiguous\",\"provider\":\"openai\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(2)) {
                let err_msg = v["error"]["message"].as_str().unwrap_or("");
                assert!(err_msg.contains("mixes subscription") || err_msg.contains("billing_mode"), "expected mixed pool rejection: {v}");
                break;
            }
        }
        assert!(seen_auth.lock().unwrap().is_empty(), "ambiguous mixed pool must not issue any upstream HTTP call");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"sub only\",\"provider\":\"openai\",\"billing_mode\":\"subscription\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(3)) {
                assert_eq!(v["result"]["final_text"], "BILLING_OK");
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"metered only\",\"provider\":\"openai\",\"billing_mode\":\"metered\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(4)) {
                assert_eq!(v["result"]["final_text"], "BILLING_OK");
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"bad mode\",\"provider\":\"openai\",\"billing_mode\":\"invalid\"}}\n").await.unwrap();
        let bad_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(bad_resp["error"]["code"], json!(-32602));

        let recorded = seen_auth.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert!(recorded[0].contains("SUB_TOKEN_ONLY"), "{recorded:?}");
        assert!(recorded[1].contains("METERED_KEY_ONLY"), "{recorded:?}");

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    async fn setup_mock_openai_chat_agent(
        addr: std::net::SocketAddr,
    ) -> (tempfile::TempDir, Arc<ExecContext>, AgentLoop) {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = WireKind::OpenAiChat;
        oai.base_url = format!("http://{addr}/v1");

        let vault = CredentialVault::new(dir.path().join("vault"));
        vault
            .upsert_account(AccountRecord {
                id: "oai-1".into(),
                provider: "openai".into(),
                label: "test".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "sk-oai-test".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: None,
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool));
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(dir.path().join("sessions"), "lim").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(dir.path().join("rec.jsonl")).unwrap();
        let state = TaskState::new("lim", "limits test");
        let id = AttemptIdentity::new("lim", "r1", "t1");
        let ctx = Arc::new(ExecContext::new(
            &ws,
            SandboxPolicy::WorkspaceWrite,
            SandboxConfig::None,
            HookRunner::disabled(),
            blobs,
            tree,
            ledger,
            state,
            id.attempt_id.clone(),
        ));
        let state_path = dir.path().join("lim.task.json");
        let agent = AgentLoop::new(wire, ctx.clone(), id, Some(state_path));
        (dir, ctx, agent)
    }

    #[test]
    fn cli_parses_minimal_functional_defaults_and_unlimited_flags() {
        let run_default = Cli::try_parse_from(["aether", "run", "hello"]).unwrap();
        match run_default.cmd {
            Commands::Run {
                max_turns,
                max_tokens,
                sh_timeout,
                stream_idle_timeout,
                connect_timeout,
                ..
            } => {
                assert_eq!(max_turns.0, None);
                assert_eq!(max_tokens.0, None);
                assert_eq!(sh_timeout.0, None);
                assert_eq!(stream_idle_timeout.0, Some(300));
                assert_eq!(connect_timeout.0, Some(15));
            }
            _ => panic!("expected Run"),
        }

        let run_custom = Cli::try_parse_from([
            "aether",
            "run",
            "hello",
            "--max-turns",
            "unlimited",
            "--max-tokens",
            "250000",
            "--sh-timeout",
            "7200",
            "--stream-idle-timeout",
            "none",
            "--connect-timeout",
            "0",
        ])
        .unwrap();
        match run_custom.cmd {
            Commands::Run {
                max_turns,
                max_tokens,
                sh_timeout,
                stream_idle_timeout,
                connect_timeout,
                ..
            } => {
                assert_eq!(max_turns.0, None);
                assert_eq!(max_tokens.0, Some(250_000));
                assert_eq!(sh_timeout.0, Some(7200));
                assert_eq!(stream_idle_timeout.0, None);
                assert_eq!(connect_timeout.0, None);
            }
            _ => panic!("expected Run"),
        }

        assert!(Cli::try_parse_from(["aether", "run", "hello", "--max-tokens", "-1"]).is_err());
        assert!(Cli::try_parse_from(["aether", "serve", "--max-rpc-line-bytes", "0"]).is_ok());

        match Cli::try_parse_from(["aether", "mcp-tools"]).unwrap().cmd {
            Commands::McpTools { sh_timeout, .. } => assert_eq!(sh_timeout.0, None),
            _ => panic!("expected McpTools"),
        }
        match Cli::try_parse_from(["aether", "mcp-tools", "--sh-timeout", "7200"])
            .unwrap()
            .cmd
        {
            Commands::McpTools { sh_timeout, .. } => assert_eq!(sh_timeout.0, Some(7200)),
            _ => panic!("expected McpTools"),
        }
        assert!(Cli::try_parse_from([
            "aether",
            "wrap-claude",
            "hello",
            "--unsafe-skip-permissions",
        ])
        .is_err());
    }

    #[test]
    fn sandbox_arg_names_round_trip_through_value_enum() {
        let variants = SandboxArg::value_variants();
        assert_eq!(variants.len(), 3);
        for variant in variants {
            let name = variant.cli_name();
            assert!(!name.is_empty());
            let parsed = <SandboxArg as ValueEnum>::from_str(&name, false).unwrap();
            assert_eq!(parsed, *variant);
            assert_eq!(parsed.cli_name(), name);
        }
        let names: Vec<String> = variants.iter().map(|v| v.cli_name()).collect();
        assert_eq!(names, vec!["auto", "strict", "none"]);
    }

    #[test]
    fn sandbox_policy_arg_names_round_trip_through_value_enum() {
        let variants = SandboxPolicyArg::value_variants();
        assert_eq!(variants.len(), 3);
        for variant in variants {
            let name = variant.cli_name();
            assert!(!name.is_empty());
            let parsed = <SandboxPolicyArg as ValueEnum>::from_str(&name, false).unwrap();
            assert_eq!(parsed, *variant);
            assert_eq!(parsed.cli_name(), name);
        }
        let names: Vec<String> = variants.iter().map(|v| v.cli_name()).collect();
        assert_eq!(names, vec!["read-only", "workspace-write", "full-access"]);
    }

    #[test]
    fn operator_root_flags_parse_on_run_mcp_tools_and_wrap_claude() {
        for sub in ["run", "mcp-tools", "wrap-claude"] {
            let cli = Cli::try_parse_from([
                "aether",
                sub,
                "--read-root",
                "/a",
                "--read-root",
                "/b",
                "--write-scratch",
                "/s",
            ])
            .unwrap_or_else(|e| panic!("{sub}: {e}"));
            let (roots, scratch) = match cli.cmd {
                Commands::Run { read_root, write_scratch, .. }
                | Commands::McpTools { read_root, write_scratch, .. }
                | Commands::WrapClaude { read_root, write_scratch, .. } => (read_root, write_scratch),
                _ => panic!("{sub}: unexpected subcommand"),
            };
            assert_eq!(roots, vec![PathBuf::from("/a"), PathBuf::from("/b")], "{sub}");
            assert_eq!(scratch, Some(PathBuf::from("/s")), "{sub}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn operator_roots_are_canonicalized_disjoint_and_forwarded_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let vault = root.join("vault");
        let refs = root.join("refs");
        let scratch = root.join("scratch");
        for d in [&ws, &vault, &refs, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let dotted = refs.join("..").join("refs");
        let (roots, scratch_ok) =
            authorize_operator_roots(&ws, &vault, &[dotted], Some(&scratch)).unwrap();
        assert_eq!(roots, vec![refs.clone()]);
        assert_eq!(scratch_ok, Some(scratch.clone()));
        assert_eq!(
            operator_root_args(&roots, scratch_ok.as_deref()),
            vec![
                "--read-root".to_string(),
                refs.display().to_string(),
                "--write-scratch".to_string(),
                scratch.display().to_string()
            ]
        );
        let dup = authorize_operator_roots(&ws, &vault, &[refs.clone(), refs.clone()], None).unwrap_err();
        assert!(dup.contains("external read root not authorized"), "{dup}");
        let bad_scratch = authorize_operator_roots(&ws, &vault, std::slice::from_ref(&refs), Some(&refs)).unwrap_err();
        assert!(bad_scratch.starts_with("write scratch not authorized"), "{bad_scratch}");
        let vault_root = authorize_operator_roots(&ws, &vault, std::slice::from_ref(&vault), None).unwrap_err();
        assert!(vault_root.contains("credential vault"), "{vault_root}");
    }

    #[test]
    fn every_sandbox_name_is_accepted_by_mcp_tools_and_wrap_claude() {
        for sandbox in SandboxArg::value_variants() {
            for policy in SandboxPolicyArg::value_variants() {
                for sub in ["mcp-tools", "wrap-claude"] {
                    let mut argv: Vec<String> = vec!["aether".to_string(), sub.to_string()];
                    if sub == "wrap-claude" {
                        argv.push("hello".to_string());
                    }
                    argv.extend([
                        "--sandbox".to_string(),
                        sandbox.cli_name(),
                        "--sandbox-policy".to_string(),
                        policy.cli_name(),
                    ]);
                    assert!(Cli::try_parse_from(argv).is_ok());
                }
            }
        }
    }

    #[test]
    fn wrap_claude_parses_new_options_and_passthrough() {
        match Cli::try_parse_from(["aether", "wrap-claude", "hello"]).unwrap().cmd {
            Commands::WrapClaude {
                sh_timeout,
                events,
                resume,
                claude_args,
                json,
                ..
            } => {
                assert_eq!(sh_timeout, 0);
                assert_eq!(events, None);
                assert_eq!(resume, None);
                assert!(claude_args.is_empty());
                assert!(!json);
            }
            _ => panic!("expected WrapClaude"),
        }
        match Cli::try_parse_from([
            "aether",
            "wrap-claude",
            "do the thing",
            "--sh-timeout",
            "120",
            "--events",
            "/tmp/aether-events.jsonl",
            "--resume",
            "abc-123",
            "--json",
            "--",
            "--max-budget-usd",
            "5",
            "--dangerously-skip-permissions",
        ])
        .unwrap()
        .cmd
        {
            Commands::WrapClaude {
                prompt,
                sh_timeout,
                events,
                resume,
                claude_args,
                json,
                ..
            } => {
                assert_eq!(prompt.as_deref(), Some("do the thing"));
                assert_eq!(sh_timeout, 120);
                assert_eq!(events, Some(PathBuf::from("/tmp/aether-events.jsonl")));
                assert_eq!(resume.as_deref(), Some("abc-123"));
                assert_eq!(
                    claude_args,
                    vec![
                        "--max-budget-usd".to_string(),
                        "5".to_string(),
                        "--dangerously-skip-permissions".to_string()
                    ]
                );
                assert!(json);
            }
            _ => panic!("expected WrapClaude"),
        }
        assert!(Cli::try_parse_from(["aether", "wrap-claude", "hello", "--sh-timeout", "-5"]).is_err());
    }

    fn wrap_prompt_of(argv: &[&str]) -> (Option<String>, Vec<String>) {
        let mut full = vec!["aether", "wrap-claude"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().cmd {
            Commands::WrapClaude {
                prompt,
                claude_args,
                ..
            } => (prompt, claude_args),
            _ => panic!("expected WrapClaude"),
        }
    }

    fn run_prompt_of(argv: &[&str]) -> Option<String> {
        let mut full = vec!["aether", "run"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().cmd {
            Commands::Run { prompt, .. } => prompt,
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn wrap_claude_prompt_is_optional_dash_or_positional() {
        assert_eq!(wrap_prompt_of(&[]), (None, vec![]));
        assert_eq!(wrap_prompt_of(&["-"]).0.as_deref(), Some("-"));
        assert_eq!(wrap_prompt_of(&["do it"]).0.as_deref(), Some("do it"));
        let (prompt, passthrough) = wrap_prompt_of(&["--json", "--", "--max-budget-usd", "5"]);
        assert_eq!(prompt, None);
        assert_eq!(passthrough, vec!["--max-budget-usd".to_string(), "5".to_string()]);
        let (prompt, passthrough) = wrap_prompt_of(&["-", "--events", "/tmp/e.jsonl", "--", "--verbose"]);
        assert_eq!(prompt.as_deref(), Some("-"));
        assert_eq!(passthrough, vec!["--verbose".to_string()]);
    }

    #[test]
    fn run_prompt_is_optional_dash_or_positional() {
        assert_eq!(run_prompt_of(&[]), None);
        assert_eq!(run_prompt_of(&["-"]).as_deref(), Some("-"));
        assert_eq!(run_prompt_of(&["fix the bug"]).as_deref(), Some("fix the bug"));
        assert_eq!(
            run_prompt_of(&["--provider", "openai", "-"]).as_deref(),
            Some("-")
        );
        assert_eq!(run_prompt_of(&["--provider", "openai"]), None);
    }

    #[test]
    fn positional_prompt_is_flagged_but_stdin_forms_are_not() {
        assert!(is_positional_prompt(&Some("hello".to_string())));
        assert!(is_positional_prompt(&Some(String::new())));
        assert!(!is_positional_prompt(&Some("-".to_string())));
        assert!(!is_positional_prompt(&None));
        assert!(POSITIONAL_PROMPT_WARNING.contains("process lists"));
        assert!(POSITIONAL_PROMPT_WARNING.contains("stdin"));
        assert!(!POSITIONAL_PROMPT_WARNING.contains('\n'));
    }

    #[test]
    fn resolve_prompt_reads_stdin_for_none_and_dash() {
        for arg in [None, Some("-".to_string())] {
            let got = resolve_prompt(arg, std::io::Cursor::new("line one\nline two\n"), false);
            assert_eq!(got.unwrap(), "line one\nline two\n");
        }
    }

    #[test]
    fn resolve_prompt_keeps_positional_without_touching_stdin() {
        struct Exploding;
        impl Read for Exploding {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("stdin must not be read for a positional prompt");
            }
        }
        assert_eq!(
            resolve_prompt(Some("inline".to_string()), Exploding, true).unwrap(),
            "inline"
        );
    }

    #[test]
    fn resolve_prompt_rejects_empty_and_tty_and_invalid_stdin() {
        let empty = resolve_prompt(None, std::io::Cursor::new(""), false).unwrap_err();
        assert_eq!(empty, "prompt from stdin is empty");
        let blank = resolve_prompt(Some("-".to_string()), std::io::Cursor::new(" \n\t\n"), false);
        assert_eq!(blank.unwrap_err(), "prompt from stdin is empty");
        let tty = resolve_prompt(None, std::io::Cursor::new("ignored"), true).unwrap_err();
        assert!(tty.contains("stdin is a terminal"));
        let tty_dash = resolve_prompt(Some("-".to_string()), std::io::Cursor::new("x"), true);
        assert!(tty_dash.is_err());
        let invalid = resolve_prompt(None, std::io::Cursor::new(vec![0xff, 0xfe, 0xfd]), false)
            .unwrap_err();
        assert!(invalid.starts_with("read prompt from stdin: "));
    }

    #[test]
    fn wrap_claude_events_help_documents_delta_filtering() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let wrap = cmd.find_subcommand("wrap-claude").unwrap();
        let events = wrap.get_arguments().find(|a| a.get_id() == "events").unwrap();
        let help = events.get_help().unwrap().to_string();
        assert!(help.contains("content_block_delta"));
        assert!(help.contains("skipped"));
    }

    #[test]
    fn cleanup_mcp_session_state_removes_only_the_per_run_files() {
        let dir = tempdir().unwrap();
        let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
        std::fs::create_dir_all(&paths.state_dir).unwrap();
        std::fs::create_dir_all(&paths.sessions_dir).unwrap();
        let sid = "mcp-abc123def456";
        let other = "mcp-0000keep0000";
        for name in [sid, other] {
            std::fs::write(paths.state_dir.join(format!("{name}.receipts.jsonl")), "r").unwrap();
            std::fs::write(paths.state_dir.join(format!("{name}.task.json")), "t").unwrap();
            std::fs::write(paths.sessions_dir.join(format!("{name}.jsonl")), "s").unwrap();
        }
        std::fs::create_dir_all(paths.sessions_dir.join(sid).join("nested")).unwrap();
        std::fs::write(paths.sessions_dir.join(sid).join("nested").join("x"), "x").unwrap();
        std::fs::write(paths.state_dir.join("regular.task.json"), "keep").unwrap();
        std::fs::write(paths.sessions_dir.join("regular.jsonl"), "keep").unwrap();

        cleanup_mcp_session_state(&paths, sid);
        assert!(!paths.state_dir.join(format!("{sid}.receipts.jsonl")).exists());
        assert!(!paths.state_dir.join(format!("{sid}.task.json")).exists());
        assert!(!paths.sessions_dir.join(format!("{sid}.jsonl")).exists());
        assert!(!paths.sessions_dir.join(sid).exists());
        assert!(paths.state_dir.join(format!("{other}.receipts.jsonl")).exists());
        assert!(paths.state_dir.join(format!("{other}.task.json")).exists());
        assert!(paths.sessions_dir.join(format!("{other}.jsonl")).exists());

        cleanup_mcp_session_state(&paths, "regular");
        assert!(paths.state_dir.join("regular.task.json").exists());
        assert!(paths.sessions_dir.join("regular.jsonl").exists());
        cleanup_mcp_session_state(&paths, sid);
    }

    #[tokio::test]
    async fn unlimited_max_turns_exceeds_24_steps_and_bounded_enforces_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let step = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                let sse = if step < 27 {
                    let arg = json!({"cmd": format!("echo s{step}")}).to_string();
                    let arg_esc = serde_json::to_string(&arg).unwrap();
                    format!(
                        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_{step}\",\"function\":{{\"name\":\"sh\",\"arguments\":{arg_esc}}}}}]}}}},{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                    )
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ALL_28_DONE\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
        let answer = agent
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "run 28 steps",
                None,
            )
            .await
            .unwrap();
        assert_eq!(answer, "ALL_28_DONE");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 28);

        let calls_bounded = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let cb2 = calls_bounded.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener2.accept().await {
                let s = cb2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let sse = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"b_{s}\",\"function\":{{\"name\":\"sh\",\"arguments\":\"{{\\\"cmd\\\":\\\"echo x\\\"}}\"}}}}]}}}},{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir2, _ctx2, mut agent2) = setup_mock_openai_chat_agent(addr2).await;
        let err = agent2
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: Some(2),
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "stop at 2",
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, "exceeded max_turns (2)");
    }

    #[tokio::test]
    async fn unbounded_turn_and_shell_cancel_cleanly_and_provider_400_passes_through() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_sleep\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"sleep 10\\\",\\\"timeout_s\\\":\\\"unlimited\\\"}\"}}]}},{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
        let (tx, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            let _ = tx.send(true);
        });
        let started = std::time::Instant::now();
        let err = agent
            .run_turn_cancellable(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: Some(None),
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "cancel sleeping sh",
                Vec::new(),
                None,
                Some(rx),
            )
            .await
            .unwrap_err();
        assert_eq!(err, "turn cancelled");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        let listener_err = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_err = listener_err.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener_err.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":"max_tokens 250000 exceeds model limit 128000"}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let (_dir2, _ctx2, mut agent2) = setup_mock_openai_chat_agent(addr_err).await;
        let err400 = agent2
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: Some(250_000),
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "huge max tokens",
                None,
            )
            .await
            .unwrap_err();
        assert!(err400.contains("400"));
        assert!(err400.contains("exceeds model limit 128000"));
    }

    #[tokio::test]
    async fn rpc_configurable_limits_omit_forward_reject_invalid_and_enforce_line_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured_bodies.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                if let Some(v) = read_http_json_body(&mut sock).await {
                    captured_srv.lock().unwrap().push(v);
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dir = tempdir().unwrap();
        let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
        let mut specs: HashMap<String, ProviderAuthSpec> = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = WireKind::OpenAiChat;
        oai.base_url = format!("http://{addr}/v1");

        let vault = CredentialVault::new(&paths.vault_dir);
        vault
            .upsert_account(AccountRecord {
                id: "oai-1".into(),
                provider: "openai".into(),
                label: "test".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "sk-oai-test".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: None,
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let wire = Arc::new(WireClient::new(http, pool.clone()));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let srv_paths = paths.clone();
        let srv_pool = pool.clone();
        let srv_wire = wire.clone();
        let srv_ws = dir.path().to_path_buf();
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams_with_limits(
                srv_r,
                srv_w,
                srv_paths,
                srv_pool,
                srv_wire,
                srv_ws,
                SandboxConfig::None,
                false,
                rpc::RpcLimits {
                    default_max_turns: None,
                    default_max_tokens: None,
                    default_shell_timeout_s: None,
                    max_rpc_line_bytes: Some(256),
                    effort_mode: EffortMode::Fixed,
                },
            )
            .await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        let mut resps = Vec::new();
        cli_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .unwrap();
        resps.push(serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap()).unwrap());

        cli_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"unbounded\",\"provider\":\"openai\",\"max_turns\":\"unlimited\",\"max_tokens\":0,\"shell_timeout_s\":null}}\n")
            .await
            .unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(2)) {
                resps.push(v);
                break;
            }
        }

        cli_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"big\",\"provider\":\"openai\",\"max_tokens\":250000}}\n")
            .await
            .unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(3)) {
                resps.push(v);
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"bad1\",\"max_tokens\":-1}}\n").await.unwrap();
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"bad2\",\"max_turns\":\"bad\"}}\n").await.unwrap();
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"bad3\",\"shell_timeout_s\":true}}\n").await.unwrap();
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        while resps.len() < 7 {
            let line = lines.next_line().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id").is_some() {
                resps.push(v);
            }
        }
        srv_handle.await.unwrap().unwrap();

        assert_eq!(resps.len(), 7);
        assert_eq!(resps[0]["result"]["capabilities"]["configurable_limits"], json!(true));
        assert_eq!(resps[1]["result"]["final_text"], json!("OK"));
        assert_eq!(resps[2]["result"]["final_text"], json!("OK"));
        assert_eq!(resps[3]["error"]["code"], -32602);
        assert_eq!(resps[4]["error"]["code"], -32602);
        assert_eq!(resps[5]["error"]["code"], -32602);

        {
            let bodies = captured_bodies.lock().unwrap();
            assert_eq!(bodies.len(), 2);
            assert!(bodies[0].get("max_tokens").is_none());
            assert_eq!(bodies[1]["max_tokens"], json!(250_000));
        }

        let big_line = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"turn/run\",\"params\":{{\"session_id\":\"rpc-lim\",\"prompt\":\"{}\",\"provider\":\"openai\"}}}}\n",
            "x".repeat(400)
        );
        let mut out_bounded = Vec::new();
        rpc::serve_streams_with_limits(
            big_line.as_bytes(),
            &mut out_bounded,
            paths.clone(),
            pool.clone(),
            wire.clone(),
            dir.path().to_path_buf(),
            SandboxConfig::None,
            false,
            rpc::RpcLimits {
                max_rpc_line_bytes: Some(256),
                ..rpc::RpcLimits::default()
            },
        )
        .await
        .unwrap();
        let err_line: Value =
            serde_json::from_str(String::from_utf8(out_bounded).unwrap().trim()).unwrap();
        assert_eq!(err_line["error"]["code"], -32600);

        let (client_unb, server_unb) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_unb);
        let (cli_r, mut cli_w) = tokio::io::split(client_unb);
        let srv_ws = dir.path().to_path_buf();
        let unb_handle = tokio::spawn(async move {
            rpc::serve_streams_with_limits(
                srv_r,
                srv_w,
                paths,
                pool,
                wire,
                srv_ws,
                SandboxConfig::None,
                false,
                rpc::RpcLimits {
                    max_rpc_line_bytes: None,
                    ..rpc::RpcLimits::default()
                },
            )
            .await
        });
        let mut unb_lines = tokio::io::BufReader::new(cli_r).lines();
        cli_w.write_all(big_line.as_bytes()).await.unwrap();
        let mut ok_99 = None;
        while let Some(line) = unb_lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(99)) {
                ok_99 = Some(v);
                break;
            }
        }
        assert_eq!(ok_99.unwrap()["result"]["final_text"], json!("OK"));
        cli_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":100,\"method\":\"shutdown\",\"params\":{}}\n")
            .await
            .unwrap();
        let _ = unb_lines.next_line().await.unwrap().unwrap();
        unb_handle.await.unwrap().unwrap();
    }

    async fn read_http_json_body(sock: &mut tokio::net::TcpStream) -> Option<Value> {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            if let Some(hend) = header_end {
                if raw.len() >= hend + content_len {
                    return serde_json::from_slice(&raw[hend..hend + content_len]).ok();
                }
            }
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hend = pos + 4;
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    header_end = Some(hend);
                }
            }
        }
    }

    #[tokio::test]
    async fn loop_guard_nudges_once_and_allows_recovery() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_fallback = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_fallback_srv = saw_fallback.clone();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let step = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = read_http_json_body(&mut sock).await;
                if step == 3 {
                    let has_nudge = body.as_ref().is_some_and(|v| {
                        v.to_string().contains("[loop guard fallback]")
                    });
                    saw_fallback_srv.store(has_nudge, std::sync::atomic::Ordering::SeqCst);
                }
                let sse = if step < 3 {
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_stuck\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo stuck\\\"}\"}}]}},{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"RECOVERED\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let answer = agent
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "trigger loop recovery",
                Some(ev_tx),
            )
            .await
            .unwrap();

        assert_eq!(answer, "RECOVERED");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert!(saw_fallback.load(std::sync::atomic::Ordering::SeqCst));
        let mut stage1 = 0;
        while let Ok(ev) = ev_rx.try_recv() {
            if let AgentEvent::LoopFallback { stage: 1, .. } = ev {
                stage1 += 1;
            }
        }
        assert_eq!(stage1, 1);
    }

    #[tokio::test]
    async fn loop_guard_aborts_cleanly_if_loop_continues_after_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let s = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = read_http_json_body(&mut sock).await;
                let sse = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c_{s}\",\"function\":{{\"name\":\"sh\",\"arguments\":\"{{\\\"cmd\\\":\\\"echo stuck\\\"}}\"}}}}]}}}},{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let err = agent
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "stay stuck forever",
                Some(ev_tx),
            )
            .await
            .unwrap_err();

        assert!(err.starts_with("loop_detected (direct_repeat):"), "got {err}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 6);
        assert!(dir.path().join("lim.task.json").exists());
        let mut stages = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let AgentEvent::LoopFallback { stage, .. } = ev {
                stages.push(stage);
            }
        }
        assert_eq!(stages, vec![1, 2]);
    }

    #[test]
    fn format_expiry_status_explains_auto_refresh_for_expired_oauth() {
        assert_eq!(format_expiry_status(None, &AuthMethod::ApiKey), "none");
        assert_eq!(format_expiry_status(Some(42), &AuthMethod::OAuthPkce), "42s");
        assert_eq!(
            format_expiry_status(Some(-19651), &AuthMethod::OAuthPkce),
            "expired (19651s ago, auto-refresh on next use)"
        );
        assert_eq!(
            format_expiry_status(Some(0), &AuthMethod::OAuthDevice),
            "expired (0s ago, auto-refresh on next use)"
        );
        assert_eq!(
            format_expiry_status(Some(-5), &AuthMethod::ApiKey),
            "expired (5s ago)"
        );
    }

    #[tokio::test]
    async fn model_assisted_compaction_preserves_handoff_and_falls_back_on_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let summary_saw_no_tools = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let summary_saw_no_tools_srv = summary_saw_no_tools.clone();
        let post_compact_body = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let post_compact_body_srv = post_compact_body.clone();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let idx = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = read_http_json_body(&mut sock).await.unwrap();
                let has_tools = body.get("tools").is_some();
                let resp = if !has_tools {
                    summary_saw_no_tools_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"1) Inspected target.rs L1-50\\n2) Keep security tests\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                } else {
                    match idx {
                        0 => {
                            let finding = format!("Checked L1-50 of target.rs {}", "FINDING_PAD_".repeat(45));
                            let payload = serde_json::json!({
                                "choices": [{
                                    "delta": {
                                        "content": finding,
                                        "tool_calls": [{
                                            "index": 0,
                                            "id": "call_s0",
                                            "function": {
                                                "name": "sh",
                                                "arguments": "{\"cmd\":\"sed -n '1,50p' target.rs || true\"}"
                                            }
                                        }]
                                    },
                                    "finish_reason": Value::Null
                                }]
                            });
                            let sse = format!(
                                "data: {payload}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                            );
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                sse.len(),
                                sse
                            )
                        }
                        1 => {
                            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Checked L51-100\",\"tool_calls\":[{\"index\":0,\"id\":\"call_s1\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo STEP1_DONE\\\"}\"}}]},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                sse.len(),
                                sse
                            )
                        }
                        _ => {
                            *post_compact_body_srv.lock().unwrap() = body.to_string();
                            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"MODEL_HANDOFF_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                sse.len(),
                                sse
                            )
                        }
                    }
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
        let policy = CompactionPolicy {
            high_water_tokens: 120,
            pre_compact_tokens: 120,
            keep_recent_messages: 2,
            min_turns_between_compactions: 1,
        };
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        let ans = agent
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: policy,
                },
                "inspect target.rs thoroughly",
                Some(ev_tx),
            )
            .await
            .unwrap();
        assert_eq!(ans, "MODEL_HANDOFF_OK");
        assert!(summary_saw_no_tools.load(std::sync::atomic::Ordering::SeqCst));
        let req_str = post_compact_body.lock().unwrap().clone();
        assert!(req_str.contains("[COMPACTED_CONTEXT]"), "missing compacted header: {req_str}");
        assert!(req_str.contains("1) Inspected target.rs L1-50"), "missing model handoff: {req_str}");
        assert!(req_str.contains("Checked L1-50 of target.rs"), "missing assistant finding: {req_str}");
        assert!(req_str.contains("sed -n '1,50p' target.rs"), "missing action trace: {req_str}");
        let mut compacted_events = 0usize;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, AgentEvent::ContextCompacted { .. }) {
                compacted_events += 1;
            }
        }
        assert!(compacted_events >= 1);

        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let fallback_body = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let fallback_body_srv = fallback_body.clone();
        let calls2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls2_srv = calls2.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener2.accept().await {
                let idx = calls2_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = read_http_json_body(&mut sock).await.unwrap();
                let resp = if body.get("tools").is_none() {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_string()
                } else if idx == 0 {
                    let finding = format!("KEEP_THIS_FINDING {}", "FALLBACK_PAD_".repeat(45));
                    let payload = serde_json::json!({
                        "choices": [{
                            "delta": {
                                "content": finding,
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_f0",
                                    "function": {
                                        "name": "sh",
                                        "arguments": "{\"cmd\":\"echo PROBE_KEEP_CMD\"}"
                                    }
                                }]
                            },
                            "finish_reason": Value::Null
                        }]
                    });
                    let sse = format!(
                        "data: {payload}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                } else if idx == 1 {
                    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_f1\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo F1\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                } else {
                    *fallback_body_srv.lock().unwrap() = body.to_string();
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"FALLBACK_HANDOFF_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir2, _ctx2, mut agent2) = setup_mock_openai_chat_agent(addr2).await;
        let ans2 = agent2
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: policy,
                },
                "test deterministic fallback",
                None,
            )
            .await
            .unwrap();
        assert_eq!(ans2, "FALLBACK_HANDOFF_OK");
        let fb_str = fallback_body.lock().unwrap().clone();
        assert!(fb_str.contains("KEEP_THIS_FINDING"), "missing fallback finding: {fb_str}");
        assert!(fb_str.contains("sh: echo PROBE_KEEP_CMD"), "missing fallback action trace: {fb_str}");
    }

    #[tokio::test]
    async fn usage_jsonl_and_cow_branch_collapse_e2e() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = calls.clone();
        let saw_collapsed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_collapsed_srv = saw_collapsed.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let step = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = read_http_json_body(&mut sock).await;
                let sse = if step == 0 {
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_mut\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"cmd\\\":\\\"echo corrupted > target.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                } else if step <= 3 {
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_fail\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"cmd\\\":\\\"cat nonexistent_file_xyz\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                } else {
                    let has_collapse = body.as_ref().is_some_and(|v| {
                        let s = v.to_string();
                        s.contains("[loop guard fallback]") && s.contains("[branch collapsed")
                    });
                    saw_collapsed_srv.store(has_collapse, std::sync::atomic::Ordering::SeqCst);
                    "data: {\"choices\":[{\"delta\":{\"content\":\"COLLAPSE_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (dir, ctx, agent) = setup_mock_openai_chat_agent(addr).await;
        let ws = ctx.gate.workspace().to_path_buf();
        std::fs::write(ws.join("target.txt"), "clean-v1\n").unwrap();
        let usage_path = dir.path().join("test.usage.jsonl");
        let mut agent = agent
            .with_effort_mode(EffortMode::Adaptive)
            .with_usage_log_path(&usage_path);

        let ans = agent
            .run_turn(
                &AgentConfig {
                    provider: "openai".into(),
                    model: "gpt-test".into(),
                    billing_policy: BillingPolicy::StrictIsolated,
                    max_turns: None,
                    max_tokens: None,
                    reasoning_effort: Some("xhigh".into()),
                    service_tier: None,
                    stream_idle_timeout_s: None,
                    system_prompt: None,
                    turn_id: None,
                    compaction_threshold_tokens: None,
                    compaction: CompactionPolicy::default(),
                },
                "mutate then recover",
                None,
            )
            .await
            .unwrap();

        assert_eq!(ans, "COLLAPSE_OK");
        assert!(saw_collapsed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(agent.branch_collapses(), 1);
        assert_eq!(std::fs::read_to_string(ws.join("target.txt")).unwrap(), "clean-v1\n");
        let usage_lines: Vec<String> = std::fs::read_to_string(&usage_path)
            .unwrap()
            .lines()
            .map(ToString::to_string)
            .collect();
        assert_eq!(usage_lines.len(), 5);
    }
}
