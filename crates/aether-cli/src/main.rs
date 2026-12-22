mod bench;
mod config;
mod ui;
mod update;

use aether_agent::substrate::{
    ClaudeAccountPool, EventSink, ProgramStatusGuard, SubstrateEvent,
};
use aether_agent::{
    exit_hook::ExitHook, limits, load_media_attachments, substrate, AgentConfig, AgentEvent,
    AgentLoop, EffortMode, ModelRoute,
};
use aether_auth::{
    build_auth_http_client, build_authorize_url, exchange_code, poll_device_token,
    request_device_code, AccountPool, AccountRecord, AuthMethod, BillingPolicy, CredentialVault,
    LoopbackServer, PkcePair, ProviderAuthSpec, TokenSet,
};
use aether_core::{
    current_rss_bytes, run_ledger_path, turn_zero_overhead_tokens, validate_session_id,
    workspace_ledger_path, AttemptIdentity, BlobStore, CompactionPolicy, SessionTree, TaskState,
    ToolReceiptLedger, SYSTEM_PROMPT,
};
use aether_exec::{
    builtin_manifests, ExecContext, HookRunner, SupervisorLauncher, AETHER_JOB_DIR_ENV,
    BG_RUNNER_SUBCOMMAND,
};
use aether_mcp::{self as mcp, mcp_bridge, resolve_in_path};
use aether_policy::{SandboxConfig, SandboxPolicy};
use aether_rpc::{self as rpc, bg_cli, note_cli, AppPaths};
use aether_supervisor::{ReceiptCacheClient, DEFAULT_DAEMON_IDLE_SECS};
use aether_wire::{WireClient, WireTimeouts};
use clap::{Args, Parser, Subcommand, ValueEnum};
use config::{
    authorize_operator_roots, capability_line, exec_status_dir_from_env, operator_root_args,
};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use ui::Ui;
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

#[derive(Args)]
struct RunArgs {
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
        help = "Persistent working ledger JSON path (defaults to run-scoped ledger under Aether state dir; never wiped on exit)"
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
}

#[derive(Args)]
struct ServeArgs {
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
    #[arg(
        long,
        default_value_t = false,
        help = "Cancel active turns and archive sessions created on this connection when stdin reaches EOF"
    )]
    cleanup_on_eof: bool,
}

#[derive(Args)]
struct McpToolsArgs {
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
}

#[derive(Args)]
struct WrapClaudeArgs {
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
        default_value_t = 0,
        help = "Optional token threshold to force a baton handoff at a clean tool boundary (default 0 = disabled; handoffs only trigger on actual runtime/provider limit signals)"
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
        help = "Persistent working ledger JSON path shared across sessions and batons (defaults to run-scoped ledger)"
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
}

#[derive(Subcommand)]
enum Commands {
    Run(Box<RunArgs>),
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
        sub: Box<AuthCmd>,
    },
    Session {
        #[command(subcommand)]
        sub: SessionCmd,
    },
    Driver {
        #[command(subcommand)]
        sub: DriverCmd,
    },
    Serve(Box<ServeArgs>),
    Bench,
    InspectPrompt,
    Doctor,
    Setup,
    #[command(about = "Check or atomically update aether from GitHub release artifacts")]
    Update(update::UpdateArgs),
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
    McpTools(Box<McpToolsArgs>),
    WrapClaude(Box<WrapClaudeArgs>),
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
        std::process::exit(aether_supervisor::run_supervisor_main());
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
        std::process::exit(aether_supervisor::run_bg_runner_main(&job_dir, &job_id));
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
    if let Err(e) = rt.block_on(Box::pin(real_main())) {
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
            let out = Box::pin(bg_cli::run_bg_cli(&args, None)).await?;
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
                return Box::pin(aether_supervisor::serve_auto_idle_receipt_daemon(
                    &socket,
                    &cache_dir,
                    std::time::Duration::from_secs(idle_timeout.max(1)),
                ))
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
            std::process::exit(Box::pin(mcp_bridge::run_cli(argv)).await);
        }
        Commands::Bench => {
            return Box::pin(bench::run_bench_suite()).await;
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
        Commands::McpTools(args) => {
            return Box::pin(handle_mcp_tools(paths, *args)).await;
        }
        Commands::WrapClaude(args) => {
            return Box::pin(handle_wrap_claude(paths, *args)).await;
        }
        Commands::Update(args) => {
            return Box::pin(update::run_update(args)).await;
        }
        _ => {}
    }

    let specs = ProviderAuthSpec::load_with_overrides(Some(&paths.providers_toml))
        .map_err(|e| e.to_string())?;
    let vault = CredentialVault::new(&paths.vault_dir);
    let auth_http = build_auth_http_client().map_err(|e| e.to_string())?;
    let (connect_timeout_s, stream_idle_timeout_s) = match &cli.cmd {
        Commands::Run(args) => (args.connect_timeout.0, args.stream_idle_timeout.0),
        Commands::Serve(args) => (args.connect_timeout.0, args.stream_idle_timeout.0),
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
        Commands::Auth { sub } => {
            Box::pin(handle_auth(&paths, &specs, &auth_http, &pool, *sub)).await?;
        }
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
        Commands::Serve(args) => {
            Box::pin(handle_serve(paths, pool, wire, *args)).await?;
        }
        Commands::Run(args) => {
            Box::pin(handle_run(paths, pool, wire, *args)).await?;
        }
        Commands::Doctor => {
            run_doctor(&paths, &pool);
        }
        Commands::Setup => {
            Box::pin(run_setup(&paths, &specs, &auth_http, &pool)).await?;
        }
        Commands::InspectPrompt
        | Commands::Bench
        | Commands::Driver { .. }
        | Commands::McpTools(_)
        | Commands::Mcp { .. }
        | Commands::WrapClaude(_)
        | Commands::ApplyPatch { .. }
        | Commands::Note { .. }
        | Commands::Bg { .. }
        | Commands::ReceiptService { .. }
        | Commands::Update(_) => {}
    }
    Ok(())
}

async fn handle_mcp_tools(paths: AppPaths, args: McpToolsArgs) -> Result<(), String> {
    let McpToolsArgs {
        workspace,
        sandbox,
        sandbox_policy,
        trust_hooks,
        sh_timeout,
        read_root,
        write_scratch,
        ledger,
        exec_detach_after,
    } = args;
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
        .with_supervisor(SupervisorLauncher::resolve_for_cli_binary()),
    );
    ctx.set_default_shell_timeout(sh_timeout.0);
    ctx.set_default_detach_after(exec_detach_after.0);
    let served = Box::pin(mcp::run_mcp_tools_server(ctx.clone())).await;
    if let Ok(st) = ctx.task_state.lock() {
        let _ = st.save_locked_merge(&ledger_path);
    }
    if served.is_ok() {
        cleanup_mcp_session_state(&paths, &sid);
    }
    served
}

async fn handle_wrap_claude(paths: AppPaths, args: WrapClaudeArgs) -> Result<(), String> {
    let WrapClaudeArgs {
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
    } = args;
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
    let run_id = format!("wc-{}", &Uuid::new_v4().simple().to_string()[..12]);
    let ledger_path = ledger.unwrap_or_else(|| run_ledger_path(&paths.state_dir, &run_id));
    let job_dir = paths.state_dir.join("jobs").join(&run_id);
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
            .with_supervisor(SupervisorLauncher::resolve_for_cli_binary()),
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
    let claude_pool = (!claude_pool.is_empty()).then_some(claude_pool);
    if is_positional_prompt(&prompt) {
        eprintln!("{POSITIONAL_PROMPT_WARNING}");
    }
    let prompt = resolve_stdin_prompt(prompt)?;
    Box::pin(mcp::run_wrap_claude(mcp::WrapClaudeOptions {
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
    }))
    .await
}

async fn handle_auth(
    paths: &AppPaths,
    specs: &std::collections::HashMap<String, ProviderAuthSpec>,
    auth_http: &reqwest::Client,
    pool: &Arc<AccountPool>,
    sub: AuthCmd,
) -> Result<(), String> {
    match sub {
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
            let tok = Box::pin(perform_oauth_login(
                &spec,
                &paths.vault_dir,
                auth_http,
                &callback_path,
                no_browser,
            ))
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
            let dev = Box::pin(request_device_code(auth_http, &spec))
                .await
                .map_err(|e| e.to_string())?;
            println!(
                "Visit {} and enter code: {}",
                dev.verification_uri_complete
                    .as_deref()
                    .unwrap_or(&dev.verification_uri),
                dev.user_code
            );
            let tok = Box::pin(poll_device_token(auth_http, &spec, &dev, None))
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
    }
    Ok(())
}

async fn handle_serve(
    paths: AppPaths,
    pool: Arc<AccountPool>,
    wire: Arc<WireClient>,
    args: ServeArgs,
) -> Result<(), String> {
    let ServeArgs {
        workspace,
        sandbox,
        trust_hooks,
        max_turns,
        max_tokens,
        sh_timeout,
        max_rpc_line_bytes,
        effort_mode,
        cleanup_on_eof,
        ..
    } = args;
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
    Box::pin(rpc::run_rpc_stdio(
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
            cleanup_on_eof,
        },
    ))
    .await
}

async fn handle_run(
    paths: AppPaths,
    pool: Arc<AccountPool>,
    wire: Arc<WireClient>,
    args: RunArgs,
) -> Result<(), String> {
    let RunArgs {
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
    } = args;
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
    let task_state_path = ledger.unwrap_or_else(|| run_ledger_path(&paths.state_dir, &sid));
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
    let program_status = ProgramStatusGuard::start("run", event_sink.clone());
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
        .with_supervisor(SupervisorLauncher::resolve_for_cli_binary()),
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
                        AgentEvent::StreamRetry { attempt, max_retries, wait_ms, failover, reason } => {
                            eprintln!(
                                "[aether] stream retry {attempt}/{max_retries} wait={wait_ms}ms failover={failover}: {reason}"
                            );
                            last_stderr = std::time::Instant::now();
                        }
                        AgentEvent::KvCacheMiss {
                            step,
                            provider,
                            model,
                            reason,
                            expected_cached,
                            actual_cached,
                            missed_tokens,
                            prev_cached,
                        } => {
                            if let Some(sink) = &sink_for_printer {
                                sink.emit(&SubstrateEvent::KvCacheMiss {
                                    engine: "run".into(),
                                    step,
                                    provider: provider.clone(),
                                    model: model.clone(),
                                    reason: reason.clone(),
                                    expected_cached,
                                    actual_cached,
                                    missed_tokens,
                                    prev_cached,
                                    ts_ms: substrate::now_ms(),
                                });
                            }
                            eprintln!(
                                "[aether] kv-cache miss step={step} reason={reason} provider={provider} expected={expected_cached} actual={actual_cached} missed={missed_tokens}"
                            );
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
                            .map(aether_supervisor::read_exec_statuses)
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
        compaction_threshold_tokens: None,
        compaction: CompactionPolicy::default(),
    };
    let res = Box::pin(agent.run_turn_with_media(&cfg, &effective_prompt, attachments.blocks, Some(tx))).await;
    let _ = printer_handle.await;
    drop(exec_status_dir);
    let _ = std::io::stdout().flush();
    if res.as_ref().is_err_and(|e| substrate::is_auth_failure_text(e)) {
        program_status.waiting_auth("auth_failure");
    }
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
    program_status.finish(res.is_ok(), res.as_ref().err().map(String::as_str));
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
            "cache_misses": agent.cache_misses(),
            "cache_missed_tokens": agent.cache_missed_tokens(),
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
            "{} Process isolation: Job Object + ancestry sweep (kill-on-close; not a sandbox)",
            ui.ok_badge()
        );
        if let Ok(path_val) = std::env::var("PATH") {
            if aether_exec::windows_apps_precedes_native_in_path(&path_val, ';') {
                println!(
                    "{} PATH places Microsoft\\WindowsApps ahead of native directories (Aether demotes WindowsApps in child PATH and sweeps escaped descendants, but external hard-kills cannot intercept AppExecutionAlias breakouts)",
                    ui.warn_badge()
                );
            }
        }
    }

    #[cfg(not(windows))]
    {
        if aether_policy::macos_seatbelt_available() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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

    #[test]
    fn cli_parses_minimal_functional_defaults_and_unlimited_flags() {
        let run_default = Cli::try_parse_from(["aether", "run", "hello"]).unwrap();
        match run_default.cmd {
            Commands::Run(args) => {
                assert_eq!(args.max_turns.0, None);
                assert_eq!(args.max_tokens.0, None);
                assert_eq!(args.sh_timeout.0, None);
                assert_eq!(args.stream_idle_timeout.0, Some(300));
                assert_eq!(args.connect_timeout.0, Some(15));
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
            Commands::Run(args) => {
                assert_eq!(args.max_turns.0, None);
                assert_eq!(args.max_tokens.0, Some(250_000));
                assert_eq!(args.sh_timeout.0, Some(7200));
                assert_eq!(args.stream_idle_timeout.0, None);
                assert_eq!(args.connect_timeout.0, None);
            }
            _ => panic!("expected Run"),
        }

        assert!(Cli::try_parse_from(["aether", "run", "hello", "--max-tokens", "-1"]).is_err());
        assert!(Cli::try_parse_from(["aether", "serve", "--max-rpc-line-bytes", "0"]).is_ok());

        match Cli::try_parse_from(["aether", "mcp-tools"]).unwrap().cmd {
            Commands::McpTools(args) => assert_eq!(args.sh_timeout.0, None),
            _ => panic!("expected McpTools"),
        }
        match Cli::try_parse_from(["aether", "mcp-tools", "--sh-timeout", "7200"])
            .unwrap()
            .cmd
        {
            Commands::McpTools(args) => assert_eq!(args.sh_timeout.0, Some(7200)),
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
                Commands::Run(args) => (args.read_root, args.write_scratch),
                Commands::McpTools(args) => (args.read_root, args.write_scratch),
                Commands::WrapClaude(args) => (args.read_root, args.write_scratch),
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
    fn cli_stack_footprint_stays_well_under_windows_main_stack() {
        assert!(
            std::mem::size_of::<Commands>() <= 128,
            "Commands enum too large: {}",
            std::mem::size_of::<Commands>()
        );
        let fut = real_main();
        let fut_size = std::mem::size_of_val(&fut);
        drop(fut);
        assert!(
            fut_size <= 8192,
            "real_main future too large for Windows 1 MiB stack: {fut_size}"
        );
        let parsed = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                Cli::try_parse_from([
                    "aether",
                    "auth",
                    "add-key",
                    "--provider",
                    "mock",
                    "--key-stdin",
                ])
                .is_ok()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(parsed);
    }

    #[test]
    fn wrap_claude_parses_new_options_and_passthrough() {
        match Cli::try_parse_from(["aether", "wrap-claude", "hello"]).unwrap().cmd {
            Commands::WrapClaude(args) => {
                assert_eq!(args.sh_timeout, 0);
                assert_eq!(args.events, None);
                assert_eq!(args.resume, None);
                assert!(args.claude_args.is_empty());
                assert!(!args.json);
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
            Commands::WrapClaude(args) => {
                assert_eq!(args.prompt.as_deref(), Some("do the thing"));
                assert_eq!(args.sh_timeout, 120);
                assert_eq!(args.events, Some(PathBuf::from("/tmp/aether-events.jsonl")));
                assert_eq!(args.resume.as_deref(), Some("abc-123"));
                assert_eq!(
                    args.claude_args,
                    vec![
                        "--max-budget-usd".to_string(),
                        "5".to_string(),
                        "--dangerously-skip-permissions".to_string()
                    ]
                );
                assert!(args.json);
            }
            _ => panic!("expected WrapClaude"),
        }
        assert!(Cli::try_parse_from(["aether", "wrap-claude", "hello", "--sh-timeout", "-5"]).is_err());
    }

    fn wrap_prompt_of(argv: &[&str]) -> (Option<String>, Vec<String>) {
        let mut full = vec!["aether", "wrap-claude"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().cmd {
            Commands::WrapClaude(args) => (args.prompt, args.claude_args),
            _ => panic!("expected WrapClaude"),
        }
    }

    fn run_prompt_of(argv: &[&str]) -> Option<String> {
        let mut full = vec!["aether", "run"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().cmd {
            Commands::Run(args) => args.prompt,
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
}
