mod approval_prompts;
mod cli_index;
mod render;
mod stream;

use crate::approval_prompts::InteractiveIpcApprovalHandler;
use clap::CommandFactory;
use clap::Parser;
use clap_complete::aot::generate;
use nca_common::config::{
    NcaConfig, PermissionMode, ProviderKind, resolve_memory_path, resolve_sessions_dir,
    resolve_sessions_dir_for_read,
};
use nca_common::event::EndReason;
use nca_common::event::{AgentCommand, EventEnvelope};
use nca_common::session::{OrchestrationContext, SessionSnapshot, SessionStatus};
use nca_core::skills::SkillCatalog;
use nca_runtime::memory_store::{MemoryNote, MemoryStore};
use nca_tui::Repl;
use nca_tui::{build_resumed_session_runtime, build_session_runtime};
use std::io::{IsTerminal, Read as _, stdin, stdout};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use stream::{StreamMode, spawn_stream_task};

#[derive(Parser, Debug)]
#[command(
    name = "nca",
    version,
    about = "Native CLI AI - a Rust-powered coding assistant"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// One-shot prompt mode
    #[arg(short, long)]
    prompt: Option<String>,

    /// Start in read-only safe mode
    #[arg(short, long)]
    safe: bool,

    /// Resume the last session
    #[arg(short, long)]
    resume: bool,

    /// Start a new session instead of resuming the last one
    #[arg(long)]
    no_resume: bool,

    /// Start interactive run mode (Claude-style)
    #[arg(long)]
    run: bool,

    /// Override the active provider (e.g. minimax, commandcode, openai, anthropic, openrouter, trustedrouter, alibaba, custom)
    #[arg(long)]
    provider: Option<String>,

    /// Override the default model
    #[arg(long)]
    model: Option<String>,

    /// Enable extended thinking
    #[arg(short = 't', long)]
    enable_thinking: bool,

    /// Token budget for extended thinking
    #[arg(long, default_value = "5120")]
    thinking_budget: u32,

    /// Max response tokens (overrides config when set)
    #[arg(long)]
    max_tokens: Option<u32>,

    /// Verbose debug logging
    #[arg(short, long)]
    verbose: bool,

    /// Output structured JSON (for CI)
    #[arg(long)]
    json: bool,

    /// Streaming output format
    #[arg(long, value_enum, default_value_t = StreamMode::Human)]
    stream: StreamMode,

    /// Line-oriented REPL instead of full-screen TUI (scripts, CI, or broken approval prompts)
    #[arg(long)]
    no_tui: bool,

    /// Permission handling mode (default: from config, fallback to `default`)
    #[arg(long, value_enum)]
    permission_mode: Option<CliPermissionMode>,

    /// Max turns per run (overrides config)
    #[arg(long)]
    max_turns: Option<u32>,

    /// Internal session identifier for spawned runs
    #[arg(long, hide = true)]
    session_id: Option<String>,
}

#[derive(clap::Args, Debug)]
struct RunCommandArgs {
    /// Prompt text (optional when passing positional prompt or `-p payload.json`)
    #[arg(long)]
    prompt: Option<String>,
    /// Positional prompt text
    prompt_arg: Option<String>,
    /// OpenAI-style JSON payload file (`messages` array or object) for raw mode
    #[arg(short = 'p', long = "payload")]
    payload: Option<PathBuf>,
    /// Override active provider (e.g. commandcode, openai, anthropic, openrouter, trustedrouter)
    #[arg(long)]
    provider: Option<String>,
    #[arg(long, value_enum, default_value_t = StreamMode::Human)]
    stream: StreamMode,
    /// Model ID (repeatable with `--raw`, e.g. `-m google/gemini-3.8-flash -m Qwen/Qwen4-Max`)
    #[arg(short = 'm', long = "model")]
    model: Vec<String>,
    /// Raw completion mode: no agent system prompt, no workspace context, no tools
    #[arg(long)]
    raw: bool,
    /// System prompt text or path to a file (raw mode)
    #[arg(long)]
    system: Option<String>,
    /// Max output tokens (raw mode or one-shot override)
    #[arg(long)]
    max_tokens: Option<u32>,
    /// Reasoning effort level (e.g. low, medium, high)
    #[arg(long)]
    reasoning_effort: Option<String>,
    /// Sampling temperature
    #[arg(long)]
    temperature: Option<f32>,
    /// Nucleus sampling top_p
    #[arg(long)]
    top_p: Option<f32>,
    /// Directory to write one `<model>.md` file per model (raw mode)
    #[arg(long)]
    out: Option<PathBuf>,
    /// Append per-call JSONL metrics and cost to this file (raw mode)
    #[arg(long)]
    log: Option<PathBuf>,
    /// Stop before any call that would exceed this cumulative USD budget (raw mode)
    #[arg(long)]
    max_cost: Option<f64>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    safe: bool,
    #[arg(long, value_enum)]
    permission_mode: Option<CliPermissionMode>,
    #[arg(long, hide = true)]
    session_id: Option<String>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Serve the Agent Client Protocol on stdin/stdout (T3 Code, Zed, Termul, ...)
    Acp {
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        safe: bool,
        #[arg(long, value_enum)]
        permission_mode: Option<CliPermissionMode>,
    },
    /// Run one task in the foreground and exit (add --raw for direct completions).
    Run(Box<RunCommandArgs>),
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long, value_enum, default_value_t = StreamMode::Ndjson)]
        stream: StreamMode,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        safe: bool,
        // Serve (IPC-driven) defaults to accept-edits for non-interactive service sessions
        #[arg(long, value_enum, default_value_t = CliPermissionMode::AcceptEdits)]
        permission_mode: CliPermissionMode,
        #[arg(long, hide = true)]
        session_id: Option<String>,
    },
    /// Start a detached session in the background and return its id.
    Spawn {
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        safe: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, value_enum)]
        permission_mode: Option<CliPermissionMode>,
    },
    /// List saved sessions, filtered by status, age, or search text.
    Sessions {
        #[arg(long)]
        json: bool,
        /// Filter sessions by status (running, completed, cancelled, failed)
        #[arg(long, value_enum)]
        status: Option<SessionStatusFilter>,
        /// Filter sessions updated in the last N hours
        #[arg(long)]
        since_hours: Option<u32>,
        /// Search sessions by content/pattern
        #[arg(long)]
        search: Option<String>,
        /// Limit number of sessions shown
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Resume a saved session.
    Resume {
        session_id: String,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        safe: bool,
        #[arg(long, value_enum, default_value_t = StreamMode::Human)]
        stream: StreamMode,
        #[arg(long)]
        no_tui: bool,
        #[arg(long, value_enum)]
        permission_mode: Option<CliPermissionMode>,
    },
    /// Print or follow a session's event log.
    Logs {
        session_id: String,
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        json: bool,
    },
    /// Attach to a running session over IPC.
    Attach {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Show a session's status and metadata.
    Status {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Mark a detached session as cancelled.
    Cancel {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Manage skills: list, add, remove, update
    Skills {
        /// Output as JSON (shorthand for `nca skills list --json`)
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        command: Option<SkillsCommand>,
    },
    /// List configured MCP servers.
    Mcp {
        #[arg(long)]
        json: bool,
    },
    /// Inspect or add project memory notes.
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
        #[arg(long)]
        json: bool,
    },
    /// Show configured models, or query a provider's live catalog.
    Models {
        #[arg(long)]
        json: bool,
        /// Query live model catalog for a specific provider (e.g. commandcode, openrouter, trustedrouter, openai)
        #[arg(long)]
        provider: Option<String>,
        /// Case-insensitive substring filter for model IDs
        #[arg(long)]
        grep: Option<String>,
    },
    /// Scan a file or directory for accidental API key or secret leaks
    CheckLeaks {
        /// File or directory path to scan
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    Doctor {
        #[arg(long)]
        json: bool,
    },
    Config {
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completions for bash, zsh, fish, or PowerShell
    Completion {
        /// Shell to generate completions for
        #[arg(value_enum, default_value_t = ClapShell::Bash)]
        shell: ClapShell,
    },
    /// Autonomous research helpers (see `crates/autoresearch`, program `.md` files).
    Autoresearch {
        #[command(subcommand)]
        command: AutoresearchCmd,
    },
    /// Build or show a cached CLI index under the product home (for agents and tooling).
    Index {
        #[command(subcommand)]
        command: IndexCmd,
    },
}

#[derive(clap::Subcommand, Debug)]
enum IndexCmd {
    /// Generate `cli-index.json` for the current workspace (canonical path → stable id).
    Build {
        /// Print JSON status (path, workspace_id) instead of a one-line message
        #[arg(long)]
        json: bool,
    },
    /// Print the last generated index (requires `index build` first).
    Show {
        /// Pretty-print full JSON; otherwise print a short summary
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand, Debug)]
enum AutoresearchCmd {
    /// Run the program's metric shell command once and print the parsed metric.
    Once {
        /// Path to research program markdown (e.g. `docs/research/cli-dx-research.md`)
        program: PathBuf,
        /// Working directory (defaults to current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum ClapShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Elvish,
}

#[derive(clap::Subcommand, Debug)]
enum MemoryCommand {
    List,
    Add {
        text: String,
        #[arg(long, default_value = "note")]
        kind: String,
    },
}

#[derive(clap::Subcommand, Debug)]
enum SkillsCommand {
    /// List installed skills
    List {
        #[arg(long)]
        json: bool,
    },
    /// Install skills from a GitHub repo or local path
    Add {
        /// Source: owner/repo, GitHub URL, or local path
        source: String,
        /// Install specific skills by name (default: all)
        #[arg(short, long)]
        skill: Vec<String>,
        /// Install to ~/.nca/skills/ instead of .nca/skills/
        #[arg(short, long)]
        global: bool,
    },
    /// Remove an installed skill
    Remove {
        /// Skill command name to remove
        name: String,
        /// Remove from ~/.nca/skills/ instead of .nca/skills/
        #[arg(short, long)]
        global: bool,
    },
    /// Update installed skills from their source
    Update {
        /// Specific skill to update (default: all)
        name: Option<String>,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum CliPermissionMode {
    Default,
    Plan,
    AcceptEdits,
    DontAsk,
    BypassPermissions,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum SessionStatusFilter {
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl From<CliPermissionMode> for PermissionMode {
    fn from(value: CliPermissionMode) -> Self {
        match value {
            CliPermissionMode::Default => Self::Default,
            CliPermissionMode::Plan => Self::Plan,
            CliPermissionMode::AcceptEdits => Self::AcceptEdits,
            CliPermissionMode::DontAsk => Self::DontAsk,
            CliPermissionMode::BypassPermissions => Self::BypassPermissions,
        }
    }
}

impl CliPermissionMode {
    fn as_arg(self) -> &'static str {
        match self {
            CliPermissionMode::Default => "default",
            CliPermissionMode::Plan => "plan",
            CliPermissionMode::AcceptEdits => "accept-edits",
            CliPermissionMode::DontAsk => "dont-ask",
            CliPermissionMode::BypassPermissions => "bypass-permissions",
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    // Read-only inspection commands skip tracing setup, the multi-thread runtime,
    // signal handlers, and workspace migration.
    if let Some(result) = try_readonly_command(&cli) {
        return finish(result);
    }

    init_tracing(cli.verbose);

    // ACP is dispatched before the terminal code paths and never enters them.
    let result = match &cli.command {
        Some(Command::Acp {
            model,
            safe,
            permission_mode,
        }) => run_acp(&cli, model.clone(), *safe, *permission_mode),
        _ => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(Into::into)
            .and_then(|runtime| {
                runtime.spawn(exit_on_signal());
                runtime.block_on(try_main(cli))
            }),
    };

    finish(result)
}

fn finish(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let safe = nca_common::secrets::redact_env_secrets(&error.to_string());
            eprintln!("Error: {safe}");
            classify_exit_code(&error)
        }
    }
}

/// Handle local inspection commands without starting Tokio or migrating data.
fn try_readonly_command(cli: &Cli) -> Option<anyhow::Result<()>> {
    match &cli.command {
        Some(Command::Sessions {
            json,
            status,
            since_hours,
            search,
            limit,
        }) => Some((|| {
            if cli.verbose {
                init_tracing(true);
            }
            let config = load_config_readonly(cli)?;
            list_sessions_sync(
                &config,
                Path::new("."),
                *json,
                *status,
                *since_hours,
                search.clone(),
                *limit,
            )
        })()),
        Some(Command::Status { session_id, json }) => Some((|| {
            if cli.verbose {
                init_tracing(true);
            }
            let config = load_config_readonly(cli)?;
            show_status_sync(&config, Path::new("."), session_id, *json)
        })()),
        Some(Command::Mcp { json }) => Some((|| {
            if cli.verbose {
                init_tracing(true);
            }
            let config = load_config_readonly(cli)?;
            list_mcp_servers(&config, *json)
        })()),
        Some(Command::Config { json }) => Some((|| {
            if cli.verbose {
                init_tracing(true);
            }
            let config = load_config_readonly(cli)?;
            show_config(&config, Path::new("."), *json)
        })()),
        Some(Command::Doctor { json }) => Some((|| {
            if cli.verbose {
                init_tracing(true);
            }
            let config = load_config_readonly(cli)?;
            show_doctor(&config, Path::new("."), *json)
        })()),
        Some(Command::Models {
            json,
            provider,
            grep,
        }) if provider.is_none() && grep.is_none() => Some((|| {
            if cli.verbose {
                init_tracing(true);
            }
            let config = load_config_readonly(cli)?;
            show_models(&config, *json)
        })()),
        _ => None,
    }
}

fn init_tracing(verbose: bool) {
    let filter = if verbose { "debug" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    tracing::info!("nca starting");
}

/// Serve ACP. stdout belongs to the JSON-RPC stream: nothing else may write to it.
fn run_acp(
    cli: &Cli,
    model: Option<String>,
    safe: bool,
    permission_mode: Option<CliPermissionMode>,
) -> anyhow::Result<()> {
    let config = load_config(cli)?;
    let options = nca_acp::AcpOptions {
        // The global `--model` is applied to the startup config, but the server reloads config
        // per workspace, so pass it through explicitly.
        model: model.or_else(|| cli.model.clone()),
        safe: safe || cli.safe,
        permission_mode: permission_mode.or(cli.permission_mode).map(Into::into),
    };
    // Everything ACP does is I/O, and blocking work already goes to the blocking pool. One thread
    // avoids waking a second one for every streamed token.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.spawn(exit_on_signal());
    runtime.block_on(nca_acp::run(config, options))
}

/// Stop running commands, then exit, on Ctrl-C or a termination signal. Commands run in their own
/// process group, so the terminal's Ctrl-C reaches only nca.
async fn exit_on_signal() {
    #[cfg(unix)]
    let signal = {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            return;
        };
        tokio::select! {
            interrupt = tokio::signal::ctrl_c() => interrupt.map(|()| 2),
            _ = terminate.recv() => Ok(15),
        }
    };
    #[cfg(not(unix))]
    let signal = tokio::signal::ctrl_c().await.map(|()| 2);

    if let Ok(signal) = signal {
        nca_core::tools::shell::stop_all();
        std::process::exit(128 + signal);
    }
}

fn apply_provider_cli_override(config: &mut NcaConfig, raw: &str) -> anyhow::Result<()> {
    let kind = ProviderKind::from_cli_name(raw)
        .or_else(|| ProviderKind::parse_display_name(raw))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unknown provider `{raw}`; expected one of: {}",
                ProviderKind::ALL
                    .iter()
                    .map(|p| p.cli_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    config.set_default_provider(kind);
    Ok(())
}

/// The saved config with the global command-line overrides applied.
fn load_config(cli: &Cli) -> anyhow::Result<NcaConfig> {
    apply_cli_overrides(NcaConfig::load()?, cli)
}

fn load_config_readonly(cli: &Cli) -> anyhow::Result<NcaConfig> {
    apply_cli_overrides(NcaConfig::load_readonly()?, cli)
}

fn apply_cli_overrides(mut config: NcaConfig, cli: &Cli) -> anyhow::Result<NcaConfig> {
    if let Some(provider) = &cli.provider {
        apply_provider_cli_override(&mut config, provider)?;
    }

    if let Some(model) = &cli.model {
        config.apply_model_override(model);
    }

    if let Some(max_tokens) = cli.max_tokens {
        config.model.max_tokens = max_tokens;
    }
    if cli.enable_thinking {
        config.model.enable_thinking = true;
        config.model.thinking_budget = cli.thinking_budget;
    }
    if let Some(max_turns) = cli.max_turns {
        config.session.max_turns_per_run = max_turns;
    }
    Ok(config)
}

async fn try_main(cli: Cli) -> anyhow::Result<()> {
    let mut config = load_config(&cli)?;
    let orchestration_context = OrchestrationContext::from_env();
    let workspace_root = PathBuf::from(".");
    match cli.command {
        Some(Command::Acp { .. }) => anyhow::bail!("`nca acp` is served before this point"),
        Some(Command::Run(run_args)) => {
            let RunCommandArgs {
                prompt,
                prompt_arg,
                payload,
                provider,
                stream,
                model,
                raw,
                system,
                max_tokens,
                reasoning_effort,
                temperature,
                top_p,
                out,
                log,
                max_cost,
                json,
                safe,
                permission_mode,
                session_id,
            } = *run_args;
            if let Some(provider_name) = provider {
                apply_provider_cli_override(&mut config, &provider_name)?;
            }
            let effective_max_tokens = max_tokens.or(cli.max_tokens);
            if let Some(mt) = effective_max_tokens {
                config.model.max_tokens = mt;
            }
            if raw {
                run_raw_command(
                    config,
                    &workspace_root,
                    RawCliArgs {
                        prompt: prompt.or(prompt_arg),
                        payload,
                        models: model,
                        system,
                        max_tokens: effective_max_tokens,
                        reasoning_effort,
                        temperature,
                        top_p,
                        out,
                        log,
                        max_cost,
                        json: json || cli.json,
                    },
                )
                .await?;
            } else {
                if payload.is_some()
                    || system.is_some()
                    || out.is_some()
                    || log.is_some()
                    || max_cost.is_some()
                    || reasoning_effort.is_some()
                    || temperature.is_some()
                    || top_p.is_some()
                {
                    anyhow::bail!(
                        "flags --payload/-p, --system, --out, --log, --max-cost, --reasoning-effort, --temperature, and --top-p require `--raw`"
                    );
                }
                if model.len() > 1 {
                    anyhow::bail!(
                        "multiple -m/--model values require `--raw` (e.g. `nca run --raw -m model1 -m model2 ...`)"
                    );
                }
                if let Some(single_model) = model.into_iter().next() {
                    config.apply_model_override(&single_model);
                }
                if let Some(mode) = permission_mode {
                    config.permissions.mode = mode.into();
                }
                let prompt_text = prompt.or(prompt_arg).ok_or_else(|| {
                    anyhow::anyhow!("missing prompt; pass `--prompt <TEXT>` or a positional prompt")
                })?;
                run_one_shot(
                    config,
                    &workspace_root,
                    &prompt_text,
                    OneShotOptions {
                        stream,
                        json: json || cli.json,
                        safe: safe || cli.safe,
                        session_id,
                        orchestration_context: orchestration_context.clone(),
                    },
                )
                .await?;
            }
        }
        Some(Command::Serve {
            prompt,
            stream,
            model,
            safe,
            permission_mode,
            session_id,
        }) => {
            if let Some(model) = model {
                config.apply_model_override(&model);
            }
            // Serve always uses an explicit default (accept-edits) — not overridable from config
            config.permissions.mode = permission_mode.into();
            run_service_session(
                config,
                &workspace_root,
                prompt,
                stream,
                safe,
                session_id,
                orchestration_context.clone(),
            )
            .await?;
        }
        Some(Command::Spawn {
            prompt,
            model,
            safe,
            json,
            permission_mode,
        }) => {
            let effective_mode = permission_mode.unwrap_or(CliPermissionMode::AcceptEdits);
            config.permissions.mode = effective_mode.into();
            spawn_run(
                &workspace_root,
                &prompt,
                model
                    .as_deref()
                    .map(|model| config.model.resolve_alias(model)),
                safe,
                effective_mode,
                json,
            )
            .await?;
        }
        Some(Command::Sessions {
            json,
            status,
            since_hours,
            search,
            limit,
        }) => {
            list_sessions(
                &config,
                &workspace_root,
                json,
                status,
                since_hours,
                search,
                limit,
            )
            .await?;
        }
        Some(Command::Resume {
            session_id,
            prompt,
            model,
            safe,
            stream,
            no_tui,
            permission_mode,
        }) => {
            if let Some(model) = model {
                config.apply_model_override(&model);
            }
            if let Some(mode) = permission_mode {
                config.permissions.mode = mode.into();
            }
            resume_session(
                config,
                &workspace_root,
                &session_id,
                prompt,
                safe,
                stream,
                no_tui,
            )
            .await?;
        }
        Some(Command::Logs {
            session_id,
            follow,
            json,
        }) => {
            show_logs(&config, &workspace_root, &session_id, follow, json).await?;
        }
        Some(Command::Attach { session_id, json }) => {
            attach_session(&config, &workspace_root, &session_id, json).await?;
        }
        Some(Command::Status { session_id, json }) => {
            show_status(&config, &workspace_root, &session_id, json).await?;
        }
        Some(Command::Cancel { session_id, json }) => {
            cancel_session(&config, &workspace_root, &session_id, json).await?;
        }
        Some(Command::Skills { json, command }) => match command {
            None => {
                list_skills(&config, &workspace_root, json)?;
            }
            Some(SkillsCommand::List { json: j }) => {
                list_skills(&config, &workspace_root, j || json)?;
            }
            Some(SkillsCommand::Add {
                source,
                skill,
                global,
            }) => {
                handle_skills_add(&source, &skill, global, &workspace_root)?;
            }
            Some(SkillsCommand::Remove { name, global }) => {
                handle_skills_remove(&name, global, &workspace_root)?;
            }
            Some(SkillsCommand::Update { name }) => {
                handle_skills_update(name.as_deref(), &workspace_root)?;
            }
        },
        Some(Command::Mcp { json }) => {
            list_mcp_servers(&config, json)?;
        }
        Some(Command::Memory { command, json }) => {
            // Inside a sub-agent worktree, memory belongs to the repository that owns it.
            let state_root = std::env::current_dir()
                .map(|cwd| nca_runtime::worktree::state_root_for_workspace(&cwd))
                .unwrap_or_else(|_| workspace_root.clone());
            match command {
                MemoryCommand::List => show_memory(&config, &state_root, json).await?,
                MemoryCommand::Add { text, kind } => {
                    add_memory_note(&config, &state_root, &kind, &text, json).await?
                }
            }
        }
        Some(Command::Models {
            json,
            provider,
            grep,
        }) => {
            if provider.is_some() || grep.is_some() {
                show_provider_models_live(&config, provider.as_deref(), grep.as_deref(), json)
                    .await?;
            } else {
                show_models(&config, json)?;
            }
        }
        Some(Command::CheckLeaks { path, json }) => {
            run_check_leaks(&path, json)?;
        }
        Some(Command::Doctor { json }) => {
            show_doctor(&config, &workspace_root, json)?;
        }
        Some(Command::Config { json }) => {
            show_config(&config, &workspace_root, json)?;
        }
        Some(Command::Completion { shell }) => {
            generate_shell_completion(shell);
        }
        Some(Command::Index { command }) => match command {
            IndexCmd::Build { json } => {
                cli_index::run_index_build(&workspace_root, json).await?;
            }
            IndexCmd::Show { json } => {
                cli_index::run_index_show(&workspace_root, json).await?;
            }
        },
        Some(Command::Autoresearch { command }) => match command {
            AutoresearchCmd::Once { program, workspace } => {
                let ws = workspace.unwrap_or_else(|| workspace_root.clone());
                autoresearch_once(program, ws).await?;
            }
        },
        None => {
            if let Some(prompt) = cli.prompt.as_deref() {
                if let Some(mode) = cli.permission_mode {
                    config.permissions.mode = mode.into();
                }
                if cli.run {
                    let ipc_approval = InteractiveIpcApprovalHandler::new();
                    let mut runtime = build_session_runtime(
                        config.clone(),
                        &workspace_root,
                        cli.safe,
                        true,
                        cli.session_id,
                        Some(ipc_approval.clone()),
                        orchestration_context.clone(),
                    )
                    .await
                    .map_err(anyhow::Error::msg)?;
                    if let Some(rx) = runtime.take_event_rx() {
                        let ipc_handle = runtime.take_ipc_handle();
                        let approval_pending = runtime.take_ipc_approval_pending();
                        let _stream_task = spawn_stream_task(
                            rx,
                            cli.stream,
                            runtime.event_log_path(),
                            ipc_handle,
                            approval_pending,
                            runtime.question_pending(),
                            None,
                        );
                        let _ = runtime.run_turn(prompt).await;
                        let mut repl = Repl::new(runtime, cli.safe, true);
                        repl.run().await?;
                    }
                } else {
                    run_one_shot(
                        config,
                        &workspace_root,
                        prompt,
                        OneShotOptions {
                            stream: cli.stream,
                            json: cli.json,
                            safe: cli.safe,
                            session_id: cli.session_id,
                            orchestration_context: orchestration_context.clone(),
                        },
                    )
                    .await?;
                }
            } else {
                // First-run onboarding: show connect modal before building runtime
                let onboarding_tui = !cli.no_tui
                    && stdout().is_terminal()
                    && stdin().is_terminal()
                    && matches!(cli.stream, StreamMode::Human);
                if config.needs_onboarding() && onboarding_tui {
                    config = nca_tui::tui::onboarding::run_onboarding(config).await?;
                }

                if cli.resume {
                    if let Some(mode) = cli.permission_mode {
                        config.permissions.mode = mode.into();
                    }
                    let session_id = latest_session_id(&config, &workspace_root).await?;
                    resume_session(
                        config,
                        &workspace_root,
                        &session_id,
                        None,
                        cli.safe,
                        cli.stream,
                        cli.no_tui,
                    )
                    .await?;
                } else if cli.no_resume {
                    // Explicitly skip auto-resume; create a fresh session.
                    if cli.run {
                        eprintln!("[run-mode] interactive run profile enabled");
                    }
                    if let Some(mode) = cli.permission_mode {
                        config.permissions.mode = mode.into();
                    }
                    let use_tui = !cli.no_tui
                        && stdout().is_terminal()
                        && stdin().is_terminal()
                        && matches!(cli.stream, StreamMode::Human);
                    let approval_handler: Option<
                        std::sync::Arc<dyn nca_core::approval::ApprovalHandler>,
                    > = if use_tui {
                        None
                    } else {
                        Some(InteractiveIpcApprovalHandler::new())
                    };
                    let mut runtime = build_session_runtime(
                        config.clone(),
                        &workspace_root,
                        cli.safe,
                        true,
                        cli.session_id,
                        approval_handler,
                        orchestration_context.clone(),
                    )
                    .await
                    .map_err(anyhow::Error::msg)?;
                    if !use_tui && let Some(rx) = runtime.take_event_rx() {
                        let ipc_handle = runtime.take_ipc_handle();
                        let approval_pending = runtime.take_ipc_approval_pending();
                        let _stream_task = spawn_stream_task(
                            rx,
                            cli.stream,
                            runtime.event_log_path(),
                            ipc_handle,
                            approval_pending,
                            runtime.question_pending(),
                            None,
                        );
                    }
                    let mut repl = Repl::new(runtime, cli.safe, cli.run);
                    if use_tui {
                        repl.run_with_tui().await?;
                    } else {
                        repl.run().await?;
                    }
                } else {
                    // Auto-resume: if a last-session pointer exists and points to a valid session,
                    // resume it silently instead of creating a new session.
                    if let Ok(Some(session_id)) =
                        nca_runtime::supervisor::get_last_session_id(&config, &workspace_root).await
                    {
                        eprintln!(
                            "[session] Resuming last session {} (use --no-resume to start fresh)",
                            session_id
                        );
                        resume_session(
                            config,
                            &workspace_root,
                            &session_id,
                            None,
                            cli.safe,
                            cli.stream,
                            cli.no_tui,
                        )
                        .await?;
                    } else {
                        if cli.run {
                            eprintln!("[run-mode] interactive run profile enabled");
                        }
                        if let Some(mode) = cli.permission_mode {
                            config.permissions.mode = mode.into();
                        }
                        let use_tui = !cli.no_tui
                            && stdout().is_terminal()
                            && stdin().is_terminal()
                            && matches!(cli.stream, StreamMode::Human);
                        let approval_handler: Option<
                            std::sync::Arc<dyn nca_core::approval::ApprovalHandler>,
                        > = if use_tui {
                            None
                        } else {
                            Some(InteractiveIpcApprovalHandler::new())
                        };
                        let mut runtime = build_session_runtime(
                            config.clone(),
                            &workspace_root,
                            cli.safe,
                            true,
                            cli.session_id,
                            approval_handler,
                            orchestration_context.clone(),
                        )
                        .await
                        .map_err(anyhow::Error::msg)?;
                        if !use_tui && let Some(rx) = runtime.take_event_rx() {
                            let ipc_handle = runtime.take_ipc_handle();
                            let approval_pending = runtime.take_ipc_approval_pending();
                            let _stream_task = spawn_stream_task(
                                rx,
                                cli.stream,
                                runtime.event_log_path(),
                                ipc_handle,
                                approval_pending,
                                runtime.question_pending(),
                                None,
                            );
                        }
                        let mut repl = Repl::new(runtime, cli.safe, cli.run);
                        if use_tui {
                            repl.run_with_tui().await?;
                        } else {
                            repl.run().await?;
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

struct OneShotOptions {
    stream: StreamMode,
    json: bool,
    safe: bool,
    session_id: Option<String>,
    orchestration_context: Option<OrchestrationContext>,
}

async fn run_one_shot(
    config: NcaConfig,
    workspace_root: &Path,
    prompt: &str,
    opts: OneShotOptions,
) -> anyhow::Result<()> {
    let OneShotOptions {
        stream,
        json,
        safe,
        session_id,
        orchestration_context,
    } = opts;
    let mut runtime = build_session_runtime(
        config.clone(),
        workspace_root,
        safe,
        false,
        session_id,
        None,
        orchestration_context,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    if let Some(rx) = runtime.take_event_rx() {
        let ipc_handle = runtime.take_ipc_handle();
        let approval_pending = runtime.take_ipc_approval_pending();
        let stream_task = spawn_stream_task(
            rx,
            stream,
            runtime.event_log_path(),
            ipc_handle,
            approval_pending,
            runtime.question_pending(),
            None,
        );

        let spawn_task = runtime.take_spawn_rx().map(|spawn_rx| {
            nca_runtime::supervisor::spawn_subagent_consumer(
                spawn_rx,
                runtime.watch_parent_context(),
                runtime.workspace_root().to_path_buf(),
                config.clone(),
                // Child progress (spawned, activity, finished) goes to the parent's stream.
                runtime.event_tx(),
            )
        });

        let result = runtime.run_turn(prompt).await;
        let outcome = match result {
            Ok(output) => {
                runtime.finish(EndReason::Completed).await;
                if matches!(stream, StreamMode::Off) {
                    if json {
                        print_json(
                            &RunCommandOutput {
                                session: runtime.snapshot(),
                                output,
                                end_reason: "completed",
                            },
                            false,
                        )?;
                    } else {
                        println!("{output}");
                    }
                } else {
                    println!();
                    eprintln!("[session] {}", runtime.session_id());
                }
                Ok(())
            }
            Err(error) => {
                runtime.finish(EndReason::Error).await;
                Err(anyhow::Error::msg(error.to_string()))
            }
        };
        stream_task.abort();
        if let Some(st) = spawn_task {
            st.abort();
        }
        outcome?;
    }
    Ok(())
}

async fn run_service_session(
    config: NcaConfig,
    workspace_root: &Path,
    initial_prompt: Option<String>,
    stream: StreamMode,
    safe: bool,
    session_id: Option<String>,
    orchestration_context: Option<OrchestrationContext>,
) -> anyhow::Result<()> {
    let _ = stream;
    nca_runtime::service::run_service_session(nca_runtime::service::ServiceSessionRequest {
        config,
        workspace_root: workspace_root.to_path_buf(),
        safe_mode: safe,
        initial_prompt,
        orchestration_context,
        kind: nca_runtime::service::ServiceSessionKind::New { session_id },
    })
    .await
    .map_err(anyhow::Error::msg)
}

async fn spawn_run(
    workspace_root: &Path,
    prompt: &str,
    model: Option<String>,
    safe: bool,
    permission_mode: CliPermissionMode,
    json: bool,
) -> anyhow::Result<()> {
    // Include the pid: parallel `nca spawn` calls within one millisecond must not collide.
    let session_id = format!(
        "session-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        std::process::id()
    );
    let config = NcaConfig::load_for_workspace(workspace_root).unwrap_or_default();
    let sessions_dir = resolve_sessions_dir(&config, workspace_root);
    std::fs::create_dir_all(&sessions_dir)?;
    let spawn_log = sessions_dir.join(format!("{session_id}.spawn.log"));
    let stdout = std::fs::File::create(&spawn_log)?;
    let stderr = stdout.try_clone()?;
    let exe = std::env::current_exe()?;

    let mut command = std::process::Command::new(exe);
    command
        .arg("run")
        .arg("--prompt")
        .arg(prompt)
        .arg("--stream")
        .arg("ndjson")
        .arg("--session-id")
        .arg(&session_id)
        .arg("--permission-mode")
        .arg(permission_mode.as_arg())
        .args(if safe { vec!["--safe"] } else { vec![] });

    if let Some(model) = model {
        command.arg("--model").arg(model);
    }

    let child = command.stdout(stdout).stderr(stderr).spawn()?;

    if json {
        print_json(
            &SpawnCommandOutput {
                session_id: session_id.clone(),
                pid: child.id(),
                status_path: sessions_dir.join(format!("{session_id}.json")),
                event_log_path: sessions_dir.join(format!("{session_id}.events.jsonl")),
                spawn_log_path: spawn_log,
                socket_path: nca_runtime::ipc::IpcServer::new(&session_id).socket_path(),
                permission_mode: permission_mode.as_arg().to_string(),
                safe_mode: safe,
            },
            false,
        )?;
    } else {
        println!("{session_id}");
    }
    Ok(())
}

async fn list_sessions(
    config: &NcaConfig,
    workspace_root: &Path,
    json: bool,
    status_filter: Option<SessionStatusFilter>,
    since_hours: Option<u32>,
    search: Option<String>,
    limit: usize,
) -> anyhow::Result<()> {
    list_sessions_sync(
        config,
        workspace_root,
        json,
        status_filter,
        since_hours,
        search,
        limit,
    )
}

fn list_sessions_sync(
    config: &NcaConfig,
    workspace_root: &Path,
    json: bool,
    status_filter: Option<SessionStatusFilter>,
    since_hours: Option<u32>,
    search: Option<String>,
    limit: usize,
) -> anyhow::Result<()> {
    let store = nca_runtime::session_store::SessionStore::new(resolve_sessions_dir_for_read(
        config,
        workspace_root,
    ));
    // Short unfiltered listings come from the recent page when it is still
    // valid; anything filtered (or over one page) does the full check.
    let recent_page = if status_filter.is_none()
        && since_hours.is_none()
        && search.is_none()
        && limit <= nca_runtime::session_index::RECENT_PAGE_CAP
    {
        store.list_snapshots_recent_sync(limit)
    } else {
        None
    };
    let (mut sessions, mut unreadable) = match recent_page {
        Some(page) => (page.snapshots, page.unreadable),
        None => {
            let (mut sessions, unreadable) =
                store.list_snapshots_sync().map_err(anyhow::Error::msg)?;
            apply_session_filters(&mut sessions, status_filter, since_hours, search.as_deref());
            (sessions, unreadable)
        }
    };

    sessions.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    sessions.truncate(limit);
    unreadable.sort();
    print_sessions(sessions, unreadable, json)
}

fn apply_session_filters(
    sessions: &mut Vec<nca_common::session::SessionSnapshot>,
    status_filter: Option<SessionStatusFilter>,
    since_hours: Option<u32>,
    search: Option<&str>,
) {
    use nca_common::session::SessionStatus;

    // Apply status filter
    if let Some(status) = status_filter {
        sessions.retain(|s| match status {
            SessionStatusFilter::Running => matches!(s.status, SessionStatus::Running),
            SessionStatusFilter::Completed => matches!(s.status, SessionStatus::Completed),
            SessionStatusFilter::Cancelled => matches!(s.status, SessionStatus::Cancelled),
            SessionStatusFilter::Failed => matches!(s.status, SessionStatus::Error),
        });
    }

    // Apply time filter
    if let Some(hours) = since_hours {
        let cutoff = chrono::Utc::now() - chrono::Duration::hours(hours as i64);
        sessions.retain(|s| s.updated_at > cutoff);
    }

    // Apply search filter
    if let Some(pattern) = search {
        let pattern_lower = pattern.to_lowercase();
        sessions.retain(|s| {
            s.id.to_lowercase().contains(&pattern_lower)
                || s.session_summary
                    .as_ref()
                    .map(|sum| sum.to_lowercase().contains(&pattern_lower))
                    .unwrap_or(false)
                || s.model.to_lowercase().contains(&pattern_lower)
        });
    }
}

fn print_sessions(
    sessions: Vec<nca_common::session::SessionSnapshot>,
    unreadable: Vec<String>,
    json: bool,
) -> anyhow::Result<()> {
    if json {
        print_json(
            &SessionListOutput {
                sessions,
                unreadable,
            },
            false,
        )?;
    } else {
        for session in sessions {
            print_human_session(&session);
        }
        for id in unreadable {
            println!("{id}\tUnreadable");
        }
    }
    Ok(())
}

async fn latest_session_id(config: &NcaConfig, workspace_root: &Path) -> anyhow::Result<String> {
    let store = nca_runtime::session_store::SessionStore::new(resolve_sessions_dir_for_read(
        config,
        workspace_root,
    ));
    store
        .latest_session_id_sync()
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("no saved sessions found to resume"))
}

async fn resume_session(
    config: NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    prompt: Option<String>,
    safe: bool,
    stream: StreamMode,
    no_tui: bool,
) -> anyhow::Result<()> {
    let use_tui = !no_tui
        && stdout().is_terminal()
        && stdin().is_terminal()
        && matches!(stream, StreamMode::Human);
    let approval_handler: Option<std::sync::Arc<dyn nca_core::approval::ApprovalHandler>> =
        if use_tui {
            None
        } else {
            Some(InteractiveIpcApprovalHandler::new())
        };
    let mut runtime = build_resumed_session_runtime(
        config,
        workspace_root,
        safe,
        true,
        session_id,
        approval_handler,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    if let Some(prompt) = prompt {
        if let Some(rx) = runtime.take_event_rx() {
            let ipc_handle = runtime.take_ipc_handle();
            let approval_pending = runtime.take_ipc_approval_pending();
            let _stream_task = spawn_stream_task(
                rx,
                stream,
                runtime.event_log_path(),
                ipc_handle,
                approval_pending,
                runtime.question_pending(),
                None,
            );
        }
        let output = runtime
            .run_turn(&prompt)
            .await
            .map_err(anyhow::Error::msg)?;
        println!("{output}");
        return Ok(());
    }

    if !use_tui && let Some(rx) = runtime.take_event_rx() {
        let ipc_handle = runtime.take_ipc_handle();
        let approval_pending = runtime.take_ipc_approval_pending();
        let _stream_task = spawn_stream_task(
            rx,
            stream,
            runtime.event_log_path(),
            ipc_handle,
            approval_pending,
            runtime.question_pending(),
            None,
        );
    }
    let mut repl = Repl::new(runtime, safe, true);
    if use_tui {
        repl.run_with_tui().await?;
    } else {
        repl.run().await?;
    }
    Ok(())
}

async fn show_logs(
    config: &NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    follow: bool,
    json: bool,
) -> anyhow::Result<()> {
    if follow {
        return attach_session(config, workspace_root, session_id, json).await;
    }
    print_log_file(config, workspace_root, session_id, json).await
}

async fn attach_session(
    config: &NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    json: bool,
) -> anyhow::Result<()> {
    let store =
        nca_runtime::session_store::SessionStore::new(resolve_sessions_dir(config, workspace_root));
    let session = store.load(session_id).await.map_err(anyhow::Error::msg)?;

    if let Some(socket_path) = session.meta.socket_path.clone() {
        let client = nca_runtime::ipc::IpcClient::new(socket_path);
        if let Ok(mut rx) = client.connect().await {
            while let Some(envelope) = rx.recv().await {
                print_event_envelope(&envelope, json)?;
            }
            return Ok(());
        }
    }

    print_log_file(config, workspace_root, session_id, json).await
}

async fn show_status(
    config: &NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    json: bool,
) -> anyhow::Result<()> {
    show_status_sync(config, workspace_root, session_id, json)
}

fn show_status_sync(
    config: &NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    json: bool,
) -> anyhow::Result<()> {
    let store = nca_runtime::session_store::SessionStore::new(resolve_sessions_dir_for_read(
        config,
        workspace_root,
    ));
    let snapshot = store
        .load_snapshot_sync(session_id)
        .map_err(anyhow::Error::msg)?;
    if json {
        print_json(&snapshot, false)?;
    } else {
        print_human_session(&snapshot);
    }
    Ok(())
}

async fn cancel_session(
    config: &NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    json: bool,
) -> anyhow::Result<()> {
    let store =
        nca_runtime::session_store::SessionStore::new(resolve_sessions_dir(config, workspace_root));
    let mut session = store.load(session_id).await.map_err(anyhow::Error::msg)?;

    if let Some(socket_path) = session.meta.socket_path.clone() {
        let client = nca_runtime::ipc::IpcClient::new(socket_path);
        let _ = client.send_command(&AgentCommand::Shutdown).await;
    }

    if let Some(pid) = session.meta.pid {
        let _ = tokio::process::Command::new("kill")
            .arg(pid.to_string())
            .output()
            .await;
    }

    session.meta.status = SessionStatus::Cancelled;
    session.meta.updated_at = chrono::Utc::now();
    session.meta.pid = None;
    session.meta.socket_path = None;
    store.save(&session).await.map_err(anyhow::Error::msg)?;
    if json {
        print_json(
            &CancelCommandOutput {
                session: session.snapshot(),
                cancelled: true,
            },
            false,
        )?;
    } else {
        println!("Cancelled {session_id}");
    }
    Ok(())
}

async fn print_log_file(
    config: &NcaConfig,
    workspace_root: &Path,
    session_id: &str,
    json: bool,
) -> anyhow::Result<()> {
    let log_path =
        resolve_sessions_dir(config, workspace_root).join(format!("{session_id}.events.jsonl"));
    let data = match tokio::fs::read_to_string(&log_path).await {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            println!("No event log found for {session_id}");
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    for line in data.lines() {
        let envelope: EventEnvelope = serde_json::from_str(line)?;
        print_event_envelope(&envelope, json)?;
    }
    Ok(())
}

fn print_human_session(session: &SessionSnapshot) {
    println!(
        "{}  status={:?}  model={}  updated={}  children={}",
        session.id,
        session.status,
        session.model,
        session.updated_at.to_rfc3339(),
        session.child_session_ids.len()
    );
    if let Some(title) = &session.title {
        println!("  name: {title}");
    }
    if let Some(summary) = &session.session_summary {
        println!("  summary: {}", summary.replace('\n', " "));
    }
}

fn print_event_envelope(envelope: &EventEnvelope, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string(envelope)?);
    } else {
        stream::render_human_event(&envelope.event);
    }
    Ok(())
}

fn list_skills(config: &NcaConfig, workspace_root: &Path, json: bool) -> anyhow::Result<()> {
    let skills = SkillCatalog::discover(workspace_root, &config.harness.skill_directories)
        .map_err(anyhow::Error::msg)?;
    if json {
        let output: Vec<_> = skills
            .into_iter()
            .map(|skill| {
                let source = skill.source_label().to_string();
                SkillOutput {
                    name: skill.name,
                    command: skill.command,
                    description: skill.description,
                    model: skill.model,
                    permission_mode: skill.permission_mode.map(|mode| format!("{mode:?}")),
                    context: format!("{:?}", skill.context),
                    source,
                    directory: skill.directory,
                }
            })
            .collect();
        print_json(&output, false)?;
    } else if skills.is_empty() {
        println!("No skills found");
    } else {
        for skill in skills {
            println!("{}", skill.summary_line());
        }
    }
    Ok(())
}

fn handle_skills_add(
    source: &str,
    skill_filter: &[String],
    global: bool,
    workspace_root: &Path,
) -> anyhow::Result<()> {
    use nca_core::skill_installer::{install_skills, parse_source};

    let parsed = parse_source(source).map_err(anyhow::Error::msg)?;
    let installed = install_skills(&parsed, skill_filter, global, workspace_root)
        .map_err(anyhow::Error::msg)?;

    let scope = if global { "(global)" } else { "(local)" };
    println!(
        "Installed {} skill(s) {scope}: {}",
        installed.len(),
        installed.join(", ")
    );
    Ok(())
}

fn handle_skills_remove(name: &str, global: bool, workspace_root: &Path) -> anyhow::Result<()> {
    use nca_core::skill_installer::remove_skill;

    remove_skill(name, global, workspace_root).map_err(anyhow::Error::msg)?;
    println!("Removed skill: {name}");
    Ok(())
}

fn handle_skills_update(name: Option<&str>, workspace_root: &Path) -> anyhow::Result<()> {
    use nca_core::skill_installer::{
        SkillLock, SkillLockEntry, copy_skill_dir, discover_skills_in_dir, git_clone_to_temp,
        git_head_commit, lock_file_path, skills_dir,
    };

    let mut updated = 0u32;
    let mut up_to_date = 0u32;
    let mut skipped = 0u32;

    for global in [false, true] {
        let lock_path = lock_file_path(global, workspace_root);
        let mut lock = SkillLock::load(&lock_path).map_err(anyhow::Error::msg)?;
        let target = skills_dir(global, workspace_root);
        let mut changed = false;

        let entries: Vec<_> = lock
            .skills
            .iter()
            .filter(|(k, _)| name.is_none() || name == Some(k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        for (skill_name, entry) in entries {
            if entry.commit.is_none() {
                eprintln!("Skipping '{skill_name}' (installed from local path)");
                skipped += 1;
                continue;
            }

            let clone_url = entry
                .source
                .strip_prefix("github:")
                .map(|repo| format!("https://github.com/{repo}.git"));

            let Some(url) = clone_url else {
                eprintln!("Skipping '{skill_name}' (unknown source format)");
                skipped += 1;
                continue;
            };

            let tmp = git_clone_to_temp(&url).map_err(anyhow::Error::msg)?;
            let new_commit = git_head_commit(tmp.path()).ok();

            if new_commit.as_deref() == entry.commit.as_deref() {
                up_to_date += 1;
                continue;
            }

            let skills_path = if tmp.path().join("skills").is_dir() {
                tmp.path().join("skills")
            } else {
                tmp.path().to_path_buf()
            };

            let discovered = discover_skills_in_dir(&skills_path).map_err(anyhow::Error::msg)?;

            if let Some((_, src_dir)) = discovered.iter().find(|(n, _)| n == &skill_name) {
                let dest = target.join(&skill_name);
                copy_skill_dir(src_dir, &dest).map_err(anyhow::Error::msg)?;
                lock.upsert(
                    &skill_name,
                    SkillLockEntry {
                        source: entry.source.clone(),
                        commit: new_commit,
                        installed_at: chrono::Utc::now().to_rfc3339(),
                    },
                );
                changed = true;
                updated += 1;
            } else {
                eprintln!("Warning: skill '{skill_name}' no longer found in source repo");
                skipped += 1;
            }
        }

        if changed {
            lock.save(&lock_path).map_err(anyhow::Error::msg)?;
        }
    }

    println!("Updated {updated}, already up-to-date {up_to_date}, skipped {skipped}");
    Ok(())
}

fn list_mcp_servers(config: &NcaConfig, json: bool) -> anyhow::Result<()> {
    if json {
        print_json(&config.mcp, false)?;
    } else if config.mcp.servers.is_empty() {
        println!("No MCP servers configured");
    } else {
        for server in config.mcp.servers.iter().filter(|server| server.enabled) {
            let target = match &server.url {
                Some(url) => format!("url={url}"),
                None => format!("command={} {}", server.command, server.args.join(" ")),
            };
            println!("{}  {}", server.name, target);
        }
    }
    Ok(())
}

async fn show_memory(config: &NcaConfig, workspace_root: &Path, json: bool) -> anyhow::Result<()> {
    let store = workspace_memory_store(config, workspace_root);
    let state = store.load().await.map_err(anyhow::Error::msg)?;
    if json {
        print_json(&state, false)?;
    } else if state.notes.is_empty() {
        println!("No memory notes stored");
    } else {
        for note in state.notes {
            println!(
                "{}  {}  {}",
                note.id,
                note.kind,
                note.title.unwrap_or_else(|| note.created_at.to_rfc3339())
            );
            println!("  {}", note.content.replace('\n', " "));
        }
    }
    Ok(())
}

async fn add_memory_note(
    config: &NcaConfig,
    workspace_root: &Path,
    kind: &str,
    text: &str,
    json: bool,
) -> anyhow::Result<()> {
    let store = workspace_memory_store(config, workspace_root);
    let note = MemoryNote {
        id: format!("{}-{}", kind, chrono::Utc::now().timestamp_millis()),
        created_at: chrono::Utc::now(),
        kind: kind.to_string(),
        title: None,
        content: text.trim().to_string(),
    };
    let state = store
        .append_note(note.clone(), config.memory.max_notes)
        .await
        .map_err(anyhow::Error::msg)?;
    if json {
        print_json(&note, false)?;
    } else {
        println!("Stored memory note {} ({})", note.id, kind);
        println!("Memory path: {}", store.path().display());
        println!("Total notes: {}", state.notes.len());
    }
    Ok(())
}

fn show_models(config: &NcaConfig, json: bool) -> anyhow::Result<()> {
    let output = ModelCatalogOutput {
        default_provider: config.provider.default.display_name().to_string(),
        default_model: config.model.default_model.clone(),
        provider_models: ProviderKind::ALL
            .into_iter()
            .map(|provider| ProviderModelOutput {
                provider: provider.display_name().to_string(),
                model: config.provider.model_for(provider).to_string(),
                base_url: config.provider.base_url_for(provider).to_string(),
                selected: provider == config.provider.default,
            })
            .collect(),
        aliases: config.model.aliases.clone(),
        thinking_enabled: config.model.enable_thinking,
        thinking_budget: config.model.thinking_budget,
    };
    if json {
        print_json(&output, false)?;
    } else {
        println!(
            "Default provider/model: {} / {}",
            output.default_provider, output.default_model
        );
        println!(
            "Thinking: {} (budget {})",
            if output.thinking_enabled { "on" } else { "off" },
            output.thinking_budget
        );
        println!("Provider models:");
        for provider in &output.provider_models {
            println!(
                "  {}{} -> {} ({})",
                provider.provider,
                if provider.selected { " [selected]" } else { "" },
                provider.model,
                provider.base_url
            );
        }
        for (alias, target) in output.aliases {
            println!("  {alias} -> {target}");
        }
    }
    Ok(())
}

fn show_doctor(config: &NcaConfig, workspace_root: &Path, json: bool) -> anyhow::Result<()> {
    let skills = SkillCatalog::discover(workspace_root, &config.harness.skill_directories)
        .map(|skills| skills.len())
        .unwrap_or(0);
    let output = DoctorOutput {
        provider: config.provider.default.display_name().to_string(),
        default_model: config.model.default_model.clone(),
        providers: ProviderKind::ALL
            .into_iter()
            .map(|provider| ProviderDoctorStatus {
                provider: provider.display_name().to_string(),
                selected: provider == config.provider.default,
                api_key_present: config.provider.api_key_present_for(provider),
                api_key_env: config.provider.api_key_env_for(provider).to_string(),
                model: config.provider.model_for(provider).to_string(),
                base_url: config.provider.base_url_for(provider).to_string(),
            })
            .collect(),
        mcp_server_count: config
            .mcp
            .servers
            .iter()
            .filter(|server| server.enabled)
            .count(),
        skill_count: skills,
        memory_path: resolve_memory_path(config, workspace_root),
    };
    if json {
        print_json(&output, false)?;
    } else {
        println!("Provider: {}", output.provider);
        println!("Default model: {}", output.default_model);
        println!("Provider readiness:");
        for provider in &output.providers {
            println!(
                "  {}{}: api_key={} ({}) model={} base_url={}",
                provider.provider,
                if provider.selected { " [selected]" } else { "" },
                if provider.api_key_present {
                    "configured"
                } else {
                    "missing"
                },
                provider.api_key_env,
                provider.model,
                provider.base_url
            );
        }
        println!("Skills discovered: {}", output.skill_count);
        println!("MCP servers enabled: {}", output.mcp_server_count);
        println!("Memory path: {}", output.memory_path.display());
        println!("MiniMax remains the default recommended path for this workspace.");
    }
    Ok(())
}

async fn autoresearch_once(program: PathBuf, workspace: PathBuf) -> anyhow::Result<()> {
    use nca_autoresearch::experiment::{ExperimentConfig, ExperimentRunner};
    use nca_autoresearch::metric_parser::MetricParser;
    use nca_autoresearch::program::ResearchProgram;

    let prog = ResearchProgram::from_file(&program).map_err(|e| anyhow::anyhow!("{e}"))?;
    let shell_cmd = prog
        .metric_command
        .command
        .trim()
        .trim_matches('`')
        .trim()
        .replace('\n', " ");
    if shell_cmd.is_empty() {
        anyhow::bail!("research program has an empty metric cmd/command");
    }

    println!("workspace: {}", workspace.display());
    println!("program:   {}", program.display());
    println!("metric:    regex {:?}", prog.metric_command.parse_regex);
    println!("running:   sh -c {}", shell_cmd);

    let cfg = ExperimentConfig {
        working_dir: workspace,
        command: "sh".into(),
        args: vec!["-c".into(), shell_cmd.to_string()],
        time_budget_seconds: prog.time_budget_seconds,
        log_file: None,
        memory_limit_gb: prog.max_memory_gb,
        kill_timeout_factor: 2,
    };
    let runner = ExperimentRunner::new(cfg);
    let output = runner
        .run_with_description("nca autoresearch once".into())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let parser = MetricParser::new();
    let metric = parser
        .extract_with_regex(&output.output, &prog.metric_command.parse_regex)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not parse metric with regex {:?} from output (first 800 chars):\n{}",
                prog.metric_command.parse_regex,
                output.output.chars().take(800).collect::<String>()
            )
        })?;

    println!("\n---");
    println!("metric value: {metric}");
    println!("experiment status: {:?}", output.status);
    println!("---");
    Ok(())
}

fn show_config(config: &NcaConfig, workspace_root: &Path, json: bool) -> anyhow::Result<()> {
    if json {
        print_json(&config.redacted_for_display(), false)?;
    } else {
        println!(
            "Global config: {}",
            nca_common::config::global_config_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<unavailable>".into())
        );
        println!(
            "Workspace config: {}",
            nca_common::config::workspace_config_path(workspace_root).display()
        );
        println!("Default provider: {:?}", config.provider.default);
        println!("Default model: {}", config.model.default_model);
        println!("Permission mode: {:?}", config.permissions.mode);
        println!("Provider endpoints:");
        for provider in ProviderKind::ALL {
            println!(
                "  {} -> model={} base_url={}",
                provider.display_name(),
                config.provider.model_for(provider),
                config.provider.base_url_for(provider)
            );
        }
        println!(
            "Memory path: {}",
            workspace_memory_store(config, workspace_root)
                .path()
                .display()
        );
        println!("Skill directories:");
        for path in &config.harness.skill_directories {
            let resolved = if path.is_absolute() {
                path.clone()
            } else {
                workspace_root.join(path)
            };
            println!("  {}", resolved.display());
        }
    }
    Ok(())
}

fn workspace_memory_store(config: &NcaConfig, workspace_root: &Path) -> MemoryStore {
    MemoryStore::new(resolve_memory_path(config, workspace_root))
}

#[derive(serde::Serialize)]
struct RunCommandOutput {
    session: SessionSnapshot,
    output: String,
    end_reason: &'static str,
}

#[derive(serde::Serialize)]
struct SpawnCommandOutput {
    session_id: String,
    pid: u32,
    status_path: PathBuf,
    event_log_path: PathBuf,
    spawn_log_path: PathBuf,
    socket_path: PathBuf,
    permission_mode: String,
    safe_mode: bool,
}

#[derive(serde::Serialize)]
struct SessionListOutput {
    sessions: Vec<SessionSnapshot>,
    unreadable: Vec<String>,
}

#[derive(serde::Serialize)]
struct CancelCommandOutput {
    session: SessionSnapshot,
    cancelled: bool,
}

#[derive(serde::Serialize)]
struct SkillOutput {
    name: String,
    command: String,
    description: Option<String>,
    model: Option<String>,
    permission_mode: Option<String>,
    context: String,
    source: String,
    directory: PathBuf,
}

#[derive(serde::Serialize)]
struct ModelCatalogOutput {
    default_provider: String,
    default_model: String,
    provider_models: Vec<ProviderModelOutput>,
    aliases: std::collections::BTreeMap<String, String>,
    thinking_enabled: bool,
    thinking_budget: u32,
}

#[derive(serde::Serialize)]
struct DoctorOutput {
    provider: String,
    default_model: String,
    providers: Vec<ProviderDoctorStatus>,
    mcp_server_count: usize,
    skill_count: usize,
    memory_path: PathBuf,
}

#[derive(serde::Serialize)]
struct ProviderModelOutput {
    provider: String,
    model: String,
    base_url: String,
    selected: bool,
}

#[derive(serde::Serialize)]
struct ProviderDoctorStatus {
    provider: String,
    selected: bool,
    api_key_present: bool,
    api_key_env: String,
    model: String,
    base_url: String,
}

fn print_json<T: serde::Serialize>(value: &T, pretty: bool) -> anyhow::Result<()> {
    let rendered = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    println!("{rendered}");
    Ok(())
}

fn generate_shell_completion(shell: ClapShell) {
    let mut cmd = Cli::command();
    let bin_name = "nca";

    match shell {
        ClapShell::Bash => {
            generate(
                clap_complete::shells::Bash,
                &mut cmd,
                bin_name,
                &mut std::io::stdout(),
            );
        }
        ClapShell::Zsh => {
            generate(
                clap_complete::shells::Zsh,
                &mut cmd,
                bin_name,
                &mut std::io::stdout(),
            );
        }
        ClapShell::Fish => {
            generate(
                clap_complete::shells::Fish,
                &mut cmd,
                bin_name,
                &mut std::io::stdout(),
            );
        }
        ClapShell::PowerShell => {
            generate(
                clap_complete::shells::PowerShell,
                &mut cmd,
                bin_name,
                &mut std::io::stdout(),
            );
        }
        ClapShell::Elvish => {
            generate(
                clap_complete::shells::Elvish,
                &mut cmd,
                bin_name,
                &mut std::io::stdout(),
            );
        }
    }
}

fn classify_exit_code(error: &anyhow::Error) -> ExitCode {
    const EXIT_CONFIGURATION: u8 = 10;
    const EXIT_RUNTIME: u8 = 11;
    const EXIT_APPROVAL: u8 = 13;
    const EXIT_CANCELLED: u8 = 130;

    let mut combined = String::new();
    for (idx, cause) in error.chain().enumerate() {
        if idx > 0 {
            combined.push_str(" | ");
        }
        combined.push_str(&cause.to_string().to_ascii_lowercase());
    }

    let code = if combined.contains("requires approval in headless mode")
        || combined.contains("requires approval; request was denied")
        || combined.contains("denied by policy")
    {
        EXIT_APPROVAL
    } else if combined.contains("run cancelled") {
        EXIT_CANCELLED
    } else if combined.contains("missing minimax api key")
        || combined.contains("missing command code api key")
        || combined.contains("missing openai api key")
        || combined.contains("missing anthropic api key")
        || combined.contains("missing openrouter api key")
        || combined.contains("missing trustedrouter api key")
        || combined.contains("missing alibaba api key")
        || combined.contains("missing custom provider api key")
        || combined.contains("failed to parse config file")
        || combined.contains("unable to determine the home directory")
        || combined.contains("invalid workspace root")
    {
        EXIT_CONFIGURATION
    } else if combined.contains("provider")
        || combined.contains("tool `")
        || combined.contains("empty response")
        || combined.contains("turn budget exceeded")
        || combined.contains("not included in your current plan")
        || combined.contains("budget_exceeded")
        || combined.contains("remained truncated")
    {
        EXIT_RUNTIME
    } else {
        1
    };

    ExitCode::from(code)
}

struct RawCliArgs {
    prompt: Option<String>,
    payload: Option<PathBuf>,
    models: Vec<String>,
    system: Option<String>,
    max_tokens: Option<u32>,
    reasoning_effort: Option<String>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    out: Option<PathBuf>,
    log: Option<PathBuf>,
    max_cost: Option<f64>,
    json: bool,
}

#[derive(serde::Serialize)]
struct RawModelJsonOutput {
    #[serde(flatten)]
    record: nca_core::raw::RawCallRecord,
    text: String,
}

#[derive(serde::Serialize)]
struct RawRunJsonOutput {
    provider: String,
    total_cost_usd: f64,
    budget_exceeded: bool,
    results: Vec<RawModelJsonOutput>,
}

async fn run_raw_command(
    config: NcaConfig,
    workspace_root: &Path,
    args: RawCliArgs,
) -> anyhow::Result<()> {
    use nca_common::message::Message;
    use nca_core::provider::ChatOptions;
    use nca_core::provider::factory::build_provider;
    use nca_core::raw::{
        RawRunConfig, apply_system_message, load_payload_file, resolve_system_arg,
        run_raw_completions,
    };

    let payload = match &args.payload {
        Some(path) => Some(load_payload_file(path)?),
        None => None,
    };

    let mut messages = payload
        .as_ref()
        .map(|p| p.messages.clone())
        .unwrap_or_default();

    if let Some(sys_arg) = &args.system {
        let sys_text = resolve_system_arg(sys_arg)?;
        apply_system_message(&mut messages, sys_text);
    }

    if let Some(prompt_text) = args.prompt {
        messages.push(Message::user(prompt_text));
    } else if messages.is_empty() && !stdin().is_terminal() {
        let mut buf = String::new();
        stdin().read_to_string(&mut buf)?;
        if !buf.trim().is_empty() {
            messages.push(Message::user(buf));
        }
    }

    if messages.is_empty() {
        anyhow::bail!("raw mode requires a prompt, `-p payload.json`, or piped stdin");
    }

    let models: Vec<String> = if !args.models.is_empty() {
        args.models
    } else if let Some(m) = payload.as_ref().and_then(|p| p.model.clone()) {
        vec![m]
    } else {
        vec![config.model.default_model.clone()]
    };

    let options = ChatOptions {
        max_tokens: args
            .max_tokens
            .or_else(|| payload.as_ref().and_then(|p| p.max_tokens)),
        temperature: args
            .temperature
            .or_else(|| payload.as_ref().and_then(|p| p.temperature)),
        top_p: args
            .top_p
            .or_else(|| payload.as_ref().and_then(|p| p.top_p)),
        reasoning_effort: args
            .reasoning_effort
            .or_else(|| payload.as_ref().and_then(|p| p.reasoning_effort.clone())),
        extra_headers: Default::default(),
    };

    let provider = build_provider(&config).map_err(|e| anyhow::anyhow!("{e}"))?;

    let mut raw_cfg = RawRunConfig::new(
        config.provider.default,
        models,
        messages,
        config.model.max_tokens,
    );
    raw_cfg.options = options;
    raw_cfg.out_dir = args.out.clone();
    raw_cfg.log_path = args.log.clone();
    raw_cfg.max_cost_usd = args.max_cost;
    raw_cfg.price_overrides = config.pricing.clone();
    raw_cfg.workspace_root = workspace_root.to_path_buf();

    let summary = run_raw_completions(provider.as_ref(), &raw_cfg).await?;

    if args.json {
        let out = RawRunJsonOutput {
            provider: config.provider.default.cli_name().to_string(),
            total_cost_usd: summary.total_cost_usd,
            budget_exceeded: summary.budget_exceeded,
            results: summary
                .results
                .iter()
                .map(|r| RawModelJsonOutput {
                    record: r.record.clone(),
                    text: r.text.clone(),
                })
                .collect(),
        };
        print_json(&out, false)?;
    } else if args.out.is_some() {
        for r in &summary.results {
            let cost_str = r
                .record
                .cost_usd
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "n/a".into());
            if r.record.status == "ok" {
                println!(
                    "{} -> {} (in={}, out={}, cost={}, {}ms{})",
                    r.record.model,
                    r.record.output_file.as_deref().unwrap_or("-"),
                    r.record.input_tokens,
                    r.record.output_tokens,
                    cost_str,
                    r.record.latency_ms,
                    if r.record.retries > 0 {
                        format!(", retries={}", r.record.retries)
                    } else {
                        String::new()
                    }
                );
            } else {
                eprintln!(
                    "{} [{}]: {}",
                    r.record.model,
                    r.record.status,
                    r.record.error.as_deref().unwrap_or("failed")
                );
            }
        }
    } else if summary.results.len() == 1 {
        let r = &summary.results[0];
        if r.record.status == "ok" {
            print!("{}", r.text);
            if !r.text.ends_with('\n') {
                println!();
            }
        } else {
            eprintln!(
                "{} [{}]: {}",
                r.record.model,
                r.record.status,
                r.record.error.as_deref().unwrap_or("failed")
            );
        }
    } else {
        for r in &summary.results {
            if r.record.status == "ok" {
                println!("=== {} ===", r.record.model);
                print!("{}", r.text);
                if !r.text.ends_with('\n') {
                    println!();
                }
                println!();
            } else {
                eprintln!(
                    "=== {} [{}] ===\n{}",
                    r.record.model,
                    r.record.status,
                    r.record.error.as_deref().unwrap_or("failed")
                );
            }
        }
    }

    if summary.has_failures() {
        let first_err = summary
            .results
            .iter()
            .find_map(|r| r.record.error.clone())
            .unwrap_or_else(|| "one or more raw completion calls failed".into());
        anyhow::bail!("{first_err}");
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct ProviderCatalogJsonOutput {
    provider: String,
    base_url: String,
    filter: Option<String>,
    models: Vec<nca_runtime::model_limits_api::DiscoveredModel>,
}

async fn show_provider_models_live(
    config: &NcaConfig,
    provider_arg: Option<&str>,
    grep: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let provider = match provider_arg {
        Some(name) => ProviderKind::from_cli_name(name)
            .or_else(|| ProviderKind::parse_display_name(name))
            .ok_or_else(|| anyhow::anyhow!("unknown provider `{name}`"))?,
        None => config.provider.default,
    };
    let plan_cache = nca_core::provider::plan_cache::PlanBlockedCache::default_location();
    let mut models = nca_runtime::model_limits_api::fetch_provider_models_detailed(
        config,
        provider,
        plan_cache.as_ref(),
    )
    .await;

    if let Some(needle) = grep {
        let needle_lower = needle.to_ascii_lowercase();
        models.retain(|m| m.id.to_ascii_lowercase().contains(&needle_lower));
    }

    if json {
        let payload = ProviderCatalogJsonOutput {
            provider: provider.cli_name().to_string(),
            base_url: config.provider.base_url_for(provider).to_string(),
            filter: grep.map(String::from),
            models,
        };
        print_json(&payload, false)?;
    } else {
        println!(
            "Provider: {} ({})",
            provider.display_name(),
            config.provider.base_url_for(provider)
        );
        if models.is_empty() {
            println!("  (no matching models)");
        } else {
            for m in &models {
                let ep = m
                    .endpoint
                    .as_deref()
                    .map(|e| format!("  [{e}]"))
                    .unwrap_or_default();
                let blocked = if m.plan_blocked {
                    format!(
                        "  [PLAN-BLOCKED: {}]",
                        m.blocked_reason.as_deref().unwrap_or("MODEL_NOT_IN_PLAN")
                    )
                } else {
                    String::new()
                };
                println!("  {}{}{}", m.id, ep, blocked);
            }
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct CheckLeaksOutput {
    path: String,
    clean: bool,
    findings: Vec<nca_common::secrets::LeakFinding>,
}

fn run_check_leaks(path: &Path, json: bool) -> anyhow::Result<()> {
    let env_secrets = nca_common::secrets::collect_named_env_secrets(&[]);
    let findings = nca_common::secrets::scan_path_for_leaks(path, &env_secrets)
        .map_err(|err| anyhow::anyhow!("failed to scan {}: {err}", path.display()))?;
    let clean = findings.is_empty();

    if json {
        let out = CheckLeaksOutput {
            path: path.display().to_string(),
            clean,
            findings: findings.clone(),
        };
        print_json(&out, false)?;
    } else if clean {
        println!("No secret leaks found in {}", path.display());
    } else {
        eprintln!(
            "Found {} potential secret leak(s) in {}:",
            findings.len(),
            path.display()
        );
        for f in &findings {
            eprintln!("  {}:{} [{}]", f.path.display(), f.line, f.label);
        }
    }

    if !clean {
        anyhow::bail!(
            "detected {} potential secret leak(s) in {}",
            findings.len(),
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_top_level_run_mode() {
        let cli = Cli::try_parse_from(["nca", "--run"]).expect("should parse run mode");
        assert!(cli.run);
        assert!(cli.command.is_none());
    }

    #[test]
    fn parses_run_subcommand_model_override() {
        let cli =
            Cli::try_parse_from(["nca", "run", "--prompt", "hello", "--model", "MiniMax-M2.5"])
                .expect("should parse run subcommand");

        match cli.command {
            Some(Command::Run(args)) => {
                assert_eq!(args.model, vec!["MiniMax-M2.5".to_string()]);
            }
            _ => panic!("expected run subcommand"),
        }
    }

    #[test]
    fn parses_raw_mode_flags_and_repeatable_models() {
        let cli = Cli::try_parse_from([
            "nca",
            "run",
            "--raw",
            "--provider",
            "commandcode",
            "--system",
            "brief.md",
            "--max-tokens",
            "16000",
            "--reasoning-effort",
            "low",
            "--temperature",
            "0.4",
            "--top-p",
            "0.9",
            "-m",
            "google/gemini-3.8-flash",
            "-m",
            "Qwen/Qwen4-Max",
            "--out",
            "results/",
            "--log",
            "calls.jsonl",
            "--max-cost",
            "1.5",
            "Write headlines",
        ])
        .expect("should parse raw mode run subcommand");

        match cli.command {
            Some(Command::Run(args)) => {
                assert!(args.raw);
                assert_eq!(args.provider.as_deref(), Some("commandcode"));
                assert_eq!(args.system.as_deref(), Some("brief.md"));
                assert_eq!(args.max_tokens, Some(16000));
                assert_eq!(args.reasoning_effort.as_deref(), Some("low"));
                assert_eq!(args.temperature, Some(0.4));
                assert_eq!(args.top_p, Some(0.9));
                assert_eq!(
                    args.model,
                    vec![
                        "google/gemini-3.8-flash".to_string(),
                        "Qwen/Qwen4-Max".to_string()
                    ]
                );
                assert_eq!(args.out, Some(PathBuf::from("results/")));
                assert_eq!(args.log, Some(PathBuf::from("calls.jsonl")));
                assert_eq!(args.max_cost, Some(1.5));
                assert_eq!(args.prompt_arg.as_deref(), Some("Write headlines"));
            }
            _ => panic!("expected run subcommand"),
        }
    }

    #[test]
    fn parses_models_provider_and_grep_and_check_leaks() {
        let cli = Cli::try_parse_from([
            "nca",
            "models",
            "--provider",
            "commandcode",
            "--grep",
            "gemini",
            "--json",
        ])
        .expect("parse models");
        assert!(matches!(
            cli.command,
            Some(Command::Models {
                json: true,
                provider: Some(ref p),
                grep: Some(ref g),
            }) if p == "commandcode" && g == "gemini"
        ));

        let cli2 =
            Cli::try_parse_from(["nca", "check-leaks", "results/"]).expect("parse check-leaks");
        assert!(matches!(
            cli2.command,
            Some(Command::CheckLeaks { ref path, json: false }) if path == Path::new("results/")
        ));
    }
}
