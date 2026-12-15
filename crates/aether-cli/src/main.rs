mod agent;
mod bench;
mod config;
mod mcp;
mod rpc;
mod ui;

use agent::{AgentConfig, AgentEvent, AgentLoop};
use ui::Ui;
use aether_auth::{
    build_auth_http_client, build_authorize_url, exchange_code, poll_device_token,
    request_device_code, AccountPool, AccountRecord, AuthMethod, CredentialVault, LoopbackServer,
    PkcePair, ProviderAuthSpec, TokenSet,
};
use aether_core::{
    current_rss_bytes, turn_zero_overhead_tokens, validate_session_id, AttemptIdentity, BlobStore,
    SessionTree, TaskState, ToolReceiptLedger, SYSTEM_PROMPT,
};
use aether_exec::{builtin_manifests, ExecContext, HookRunner, SandboxConfig, SandboxPolicy};
use aether_wire::WireClient;
use base64::Engine as _;
use clap::{Parser, Subcommand, ValueEnum};
use config::AppPaths;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Clone, Copy, ValueEnum)]
enum SandboxArg {
    Auto,
    Strict,
    None,
}

impl SandboxArg {
    fn as_str(self) -> &'static str {
        match self {
            SandboxArg::Auto => "auto",
            SandboxArg::Strict => "strict",
            SandboxArg::None => "none",
        }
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

#[derive(Parser)]
#[command(name = "aether", version, about = "OAuth-subscription universal Rust agent harness")]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Run {
        prompt: String,
        #[arg(long, default_value = "openai")]
        provider: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 24)]
        max_turns: u64,
        #[arg(long, default_value_t = false)]
        json: bool,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, default_value_t = false)]
        trust_hooks: bool,
        #[arg(long, default_value_t = 16384)]
        max_tokens: u32,
        #[arg(long)]
        reasoning_effort: Option<String>,
        #[arg(long)]
        service_tier: Option<String>,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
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
    },
    Bench,
    InspectPrompt,
    Doctor,
    Setup,
    McpTools {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, default_value_t = false)]
        trust_hooks: bool,
    },
    WrapClaude {
        prompt: String,
        #[arg(long, default_value = "sonnet")]
        model: String,
        #[arg(long, default_value = "medium")]
        effort: String,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long, value_enum, default_value = "auto")]
        sandbox: SandboxArg,
        #[arg(long, default_value_t = false)]
        json: bool,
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

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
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
            println!("Turn-0 Fixed Overhead: {total} tokens (prompt={pt}, 3 tools={tt})");
            return Ok(());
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
            trust_hooks,
        } => {
            let sid = format!("mcp-{}", &Uuid::new_v4().simple().to_string()[..12]);
            let blobs = BlobStore::new(&paths.blobs_dir).map_err(|e| e.to_string())?;
            let tree = SessionTree::open_or_create(&paths.sessions_dir, &sid)
                .map_err(|e| e.to_string())?;
            let ledger = ToolReceiptLedger::open_or_create(
                paths.state_dir.join(format!("{sid}.receipts.jsonl")),
            )
            .map_err(|e| e.to_string())?;
            let task_state_path = paths.state_dir.join(format!("{sid}.task.json"));
            let state = TaskState::load_or_create(&task_state_path, &sid, "mcp-tools")
                .map_err(|e| e.to_string())?;
            let hooks =
                HookRunner::load_from_workspace(&workspace, trust_hooks).map_err(|e| e.to_string())?;
            let identity = AttemptIdentity::new(&sid, "mcp_1", "turn_1");
            let ctx = Arc::new(ExecContext::new(
                workspace,
                SandboxPolicy::WorkspaceWrite,
                sandbox.into(),
                hooks,
                blobs,
                tree,
                ledger,
                state,
                identity.attempt_id.clone(),
            ));
            return mcp::run_mcp_tools_server(ctx).await;
        }
        Commands::WrapClaude {
            prompt,
            model,
            effort,
            workspace,
            sandbox,
            json,
        } => {
            return mcp::run_wrap_claude(&prompt, &model, &effort, &workspace, sandbox.as_str(), json)
                .await;
        }
        _ => {}
    }

    let specs = ProviderAuthSpec::load_with_overrides(Some(&paths.providers_toml))
        .map_err(|e| e.to_string())?;
    let vault = CredentialVault::new(&paths.vault_dir);
    let auth_http = build_auth_http_client().map_err(|e| e.to_string())?;
    let wire_http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| e.to_string())?;
    let pool = Arc::new(
        AccountPool::load(vault, specs.clone(), auth_http.clone()).map_err(|e| e.to_string())?,
    );
    let wire = Arc::new(WireClient::new(wire_http, pool.clone()));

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
                            "{} | provider={} | label={} | method={:?} | cooldown={}s | expires_in={:?}",
                            s.id, s.provider, s.label, s.method, s.cooldown_remaining_s, s.expires_in_s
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
        } => {
            rpc::run_rpc_stdio(
                paths,
                pool,
                wire,
                workspace,
                sandbox.into(),
                trust_hooks,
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
            trust_hooks,
            reasoning_effort,
            service_tier,
            max_tokens,
            attach,
        } => {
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
            let ledger = ToolReceiptLedger::open_or_create(
                paths.state_dir.join(format!("{sid}.receipts.jsonl")),
            )
            .map_err(|e| e.to_string())?;
            let task_state_path = paths.state_dir.join(format!("{sid}.task.json"));
            let state = TaskState::load_or_create(&task_state_path, &sid, &prompt)
                .map_err(|e| e.to_string())?;
            let hooks =
                HookRunner::load_from_workspace(&workspace, trust_hooks).map_err(|e| e.to_string())?;
            let identity = AttemptIdentity::new(&sid, "run_1", "turn_1");
            let ctx = Arc::new(ExecContext::new(
                workspace,
                SandboxPolicy::WorkspaceWrite,
                sandbox.into(),
                hooks,
                blobs,
                tree,
                ledger,
                state,
                identity.attempt_id.clone(),
            ));
            let mut agent = AgentLoop::new(wire, ctx, identity, Some(task_state_path));

            let ui = Ui::detect();
            let printer = if json {
                None
            } else {
                ui.print_banner(env!("CARGO_PKG_VERSION"), &provider, &resolved_model);
                let (tx, mut rx) = mpsc::channel(64);
                let handle = tokio::spawn(async move {
                    let ui = Ui::detect();
                    while let Some(ev) = rx.recv().await {
                        match ev {
                            AgentEvent::TextDelta(d) => {
                                print!("{d}");
                                let _ = std::io::stdout().flush();
                            }
                            AgentEvent::ToolStart { name, id } => {
                                ui.print_tool_start(&name, &id);
                            }
                            AgentEvent::ToolEnd { name, is_error, .. } => {
                                ui.print_tool_end(&name, is_error);
                            }
                            AgentEvent::MeterLine(m) => {
                                ui.print_meter(&m);
                            }
                            AgentEvent::TurnDone { .. } => {}
                            AgentEvent::Error(e) => {
                                ui.print_error(&e);
                            }
                        }
                    }
                });
                Some((tx, handle))
            };

            let cfg = AgentConfig {
                provider,
                model: resolved_model,
                max_turns,
                max_tokens,
                reasoning_effort,
                service_tier,
            };
            let ev_tx = printer.as_ref().map(|(tx, _)| tx.clone());
            let res = agent
                .run_turn_with_media(&cfg, &effective_prompt, attachments.blocks, ev_tx)
                .await;
            if let Some((_, handle)) = printer {
                let _ = handle.await;
            }
            let final_text = res?;
            if json {
                let m = agent.meter();
                let u = m.cumulative;
                let summary = serde_json::json!({
                    "session_id": sid,
                    "final_text": final_text,
                    "turns": m.turns,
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
        | Commands::WrapClaude { .. } => {}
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

fn find_in_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(bin);
        candidate.is_file()
    })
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
        #[cfg(not(unix))]
        println!("{} Vault file present", ui.ok_badge());
    } else {
        println!("{} Vault not initialized yet (run `aether setup`)", ui.warn_badge());
    }

    let accounts = pool.list_status();
    if accounts.is_empty() {
        println!("{} No provider accounts connected", ui.warn_badge());
    } else {
        println!("{} Connected accounts: {}", ui.ok_badge(), accounts.len());
        for s in accounts {
            println!(
                "     - {} | provider={} | method={:?} | cooldown={}s | expires_in={:?}",
                s.id, s.provider, s.method, s.cooldown_remaining_s, s.expires_in_s
            );
        }
    }

    if aether_exec::macos_seatbelt_available() {
        println!("{} Sandbox: macOS Seatbelt available", ui.ok_badge());
    } else {
        println!("{} Sandbox: PolicyGate active (OS Seatbelt unavailable)", ui.warn_badge());
    }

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
}

struct MediaAttachments {
    blocks: Vec<(String, String)>,
    notes: Vec<String>,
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

fn load_media_attachments(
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
                let mime = match ext.as_str() {
                    "jpg" | "jpeg" => "image/jpeg",
                    "webp" => "image/webp",
                    "gif" => "image/gif",
                    _ => "image/png",
                };
                let bytes = std::fs::read(path)
                    .map_err(|e| format!("read attachment {}: {e}", path.display()))?;
                media.push((
                    mime.to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use aether_auth::WireKind;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
                    max_turns: 10,
                    max_tokens: 512,
                    reasoning_effort: None,
                    service_tier: None,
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

        let mut input_bytes: Vec<u8> = Vec::new();
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n");
        input_bytes.extend_from_slice(b"\xff\xff\n");
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{}}\n");
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"../evil\"}}\n");
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/create\",\"params\":{\"session_id\":\"rpc-s1\",\"goal\":\"check rpc\"}}\n");
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-s1\",\"prompt\":\"ping\",\"provider\":\"openai\"}}\n");
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"task/state\",\"params\":{\"session_id\":\"rpc-s1\"}}\n");
        input_bytes.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n");

        let mut out_buf: Vec<u8> = Vec::new();
        rpc::serve_streams(
            input_bytes.as_slice(),
            &mut out_buf,
            paths,
            pool,
            wire,
            dir.path().to_path_buf(),
            SandboxConfig::None,
            false,
        )
        .await
        .unwrap();

        let out_str = String::from_utf8(out_buf).unwrap();
        let mut responses = Vec::new();
        for line in out_str.lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            if v.get("id").is_some() {
                responses.push(v);
            }
        }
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
}
