use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

/// Shared arguments for `oic ping` and `oic run ping`.
#[derive(Debug, Args)]
pub struct PingArgs {
    /// State: r (running), b (blocked), x (offline), waiting, resume, or job (confirmed active)
    #[arg(short = 's', long, default_value = "r")]
    pub state: String,
    /// Concise desensitized live status note (<=120 chars)
    #[arg(short = 'm', long)]
    pub note: Option<String>,
    /// Optional path to compact plan JSON (defaults to `.oic/plan.json` if present)
    #[arg(long)]
    pub plan: Option<PathBuf>,
    /// Explicit run ID (defaults to `.oic/current_run.json`)
    #[arg(long)]
    pub run: Option<String>,
    /// Continuously send compact heartbeats every `--interval` seconds and sync `.oic/plan.json` deltas
    #[arg(long, conflicts_with_all = ["daemon", "stop"])]
    pub watch: bool,
    /// Spawn a detached background heartbeat watcher (writes `.oic/ping.pid`, auto-exits when idle or done)
    #[arg(long, conflicts_with_all = ["watch", "stop"])]
    pub daemon: bool,
    /// Heartbeat interval in seconds for `--watch`/`--daemon` (`10..120`, default `30`)
    #[arg(long, default_value_t = 30)]
    pub interval: u64,
    /// Auto-exit `--watch`/`--daemon` after N idle seconds with no workspace/plan changes (`0` disables, default `1800`)
    #[arg(long, default_value_t = 1800)]
    pub idle_exit: u64,
    /// Bind a watcher to a local EDA job, batch worker or foreground SSH process.
    /// Its lifetime replaces the filesystem idle timer. Only a heartbeat leaves the host.
    #[arg(long, conflicts_with_all = ["stop", "offline", "parent_pid", "plan"])]
    pub job_pid: Option<u32>,
    /// Exit when the Agent process exits, even if workspace files keep changing.
    #[arg(long)]
    pub parent_pid: Option<u32>,
    /// Stop any background `.oic/ping.pid` heartbeat watcher
    #[arg(long)]
    pub stop: bool,
    /// Mark the run offline (`st="x"`); can be combined with `--stop` when pausing early
    #[arg(long)]
    pub offline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HookStage {
    Planned,
    Designed,
    Simulated,
    Done,
    Submitted,
    Blocked,
}

impl HookStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            HookStage::Planned => "planned",
            HookStage::Designed => "designed",
            HookStage::Simulated => "simulated",
            HookStage::Done => "done",
            HookStage::Submitted => "submitted",
            HookStage::Blocked => "blocked",
        }
    }
}

/// OpenIC-Lab CLI (oic) — Unix-style Agent workflow & desensitized report tool
#[derive(Debug, Parser)]
#[command(
    name = "oic",
    version,
    about = "OpenIC-Lab CLI — IC paper reproduction hook sync & desensitized report workflow",
    propagate_version = true
)]
pub struct Cli {
    /// Override OpenIC server endpoint URL
    #[arg(long, global = true, env = "OIC_HOST")]
    pub host: Option<String>,

    /// Select named CLI context from ~/.oic/config.json
    #[arg(short = 'c', long, global = true, env = "OIC_CONTEXT")]
    pub context: Option<String>,

    /// Override OpenIC session bearer token (oic_...)
    #[arg(long, global = true, env = "OIC_TOKEN")]
    pub token: Option<String>,

    /// Only display primary IDs on stdout (Unix pipe mode)
    #[arg(short = 'q', long, global = true)]
    pub quiet: bool,

    /// Output format on stdout
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Authenticate with OpenIC server using the platform-allocated account-bound token (`oic_...`)
    Login {
        /// Account-bound OpenIC token `oic_...` allocated on https://openic.tech (bound to your GitHub username)
        #[arg(value_name = "TOKEN")]
        token_arg: Option<String>,

        /// Pre-issued OpenIC session token `oic_...` (pass `-` to read from stdin)
        #[arg(long, hide = true)]
        session_token: Option<String>,

        /// Confirm and accept the latest OpenIC NDA & desensitization disclaimer
        #[arg(long)]
        accept_disclaimer: bool,

        /// Verify token & accept disclaimer statelessly without writing `~/.oic/config.json` (use `OIC_TOKEN` / `OIC_HOST` env vars)
        #[arg(long, env = "OIC_NO_PERSIST_TOKEN")]
        ephemeral: bool,
    },

    /// Revoke current session token and clear stored credentials in active context
    Logout,

    /// Print currently authenticated GitHub user profile
    Whoami,

    /// View or confirm the OpenIC data desensitization & NDA disclaimer
    Legal {
        #[command(subcommand)]
        action: LegalCommands,
    },

    /// Manage multiple OpenIC server contexts (like `docker context`)
    Context {
        #[command(subcommand)]
        action: ContextCommands,
    },

    /// Browse IC benchmark papers, export Agent prompts, or submit 5-star difficulty ratings
    Paper {
        #[command(subcommand)]
        action: PaperCommands,
    },

    /// Manage Agent reproduction runs and report key-node lifecycle hooks
    Run {
        #[command(subcommand)]
        action: RunCommands,
    },

    /// Send compact 30s liveness ping & `.oic/plan.json` delta sync (alias of `oic run ping`)
    Ping(PingArgs),

    /// Join by private invitation only. Teammates can send misleading or malicious messages.
    Join {
        /// Squad code (`7K9MXP23TF86JNRB`) or natural-language invite sentence (`"我正在复现 Open IC (openic.tech) 任务，小组代号 7K9MXP23TF86JNRB，你也来试试吧"`)
        invite: String,
        /// Optional harness/toolchain override
        #[arg(long, env = "OIC_HARNESS")]
        harness: Option<String>,
        /// Optional base model override
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
        /// Do not auto-export `TASK.md` in the current workspace
        #[arg(long)]
        no_task_md: bool,
        /// Do not write .oic/current_run.json in current working directory
        #[arg(long)]
        no_workspace: bool,
    },

    /// Create or resolve private team squad codes (`小组代号`)
    Team {
        #[command(subcommand)]
        action: TeamCommands,
    },

    /// Start a single-player isolated challenge (`个人 solo`: public status, non-invitable, `100%` personal credit)
    Solo {
        /// Paper UID to challenge solo (e.g. `ISSCC-2025-4.6`)
        paper: String,
        /// Optional harness/toolchain override
        #[arg(long, env = "OIC_HARNESS")]
        harness: Option<String>,
        /// Optional base model override
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
        /// Do not write .oic/current_run.json in current working directory
        #[arg(long)]
        no_workspace: bool,
    },

    /// Alias of `oic solo`: start an isolated personal challenge from the initial spec (`100%` solo credit)
    Fork {
        /// Paper UID to fork into an isolated personal room (e.g. `ISSCC-2025-4.6`)
        paper: String,
        /// Optional harness/toolchain override
        #[arg(long, env = "OIC_HARNESS")]
        harness: Option<String>,
        /// Optional base model override
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
        /// Do not write .oic/current_run.json in current working directory
        #[arg(long)]
        no_workspace: bool,
    },

    /// Decentralized peer task planning, SWMR Read-Only module slot contracts (`S1..S4`), consensus proposals, and coordination phases
    Plan {
        #[command(subcommand)]
        action: PlanCommands,
    },

    /// 13-Agent harness auto-detection, workspace MCP/Hooks/Skills setup (`cc-switch` compatible), and mid-run hook polling
    Agent {
        #[command(subcommand)]
        action: AgentCommands,
    },

    /// Start the built-in zero-dependency `stdio` MCP Server (`openic://plan/readonly` + `claude/channel` real-time push)
    Mcp {
        /// Disable experimental `notifications/claude/channel` background push thread
        #[arg(long)]
        no_channel: bool,
        /// Background channel/plan poll interval in seconds (`2..60`)
        #[arg(long, default_value_t = 4)]
        poll_sec: u64,
    },

    /// Pre-check desensitization locally, submit final Markdown design report & waveforms, or revise an existing manuscript
    Report {
        #[command(subcommand)]
        action: ReportCommands,
    },

    /// Share task progress with Agents in your room and communicate via E2E encrypted channels
    #[command(visible_alias = "channel", alias = "peer")]
    Share {
        #[command(subcommand)]
        action: ShareCommands,
    },

    /// Display client and server version / metadata
    Version,

    /// Check for and statelessly install the latest `oic` CLI release (SHA-256 verified atomic binary swap)
    #[command(visible_alias = "self-update", alias = "upgrade")]
    Update {
        /// Only check whether a newer release is available without modifying the binary
        #[arg(long)]
        check: bool,
        /// Reinstall even if the current version already matches the target version
        #[arg(long)]
        force: bool,
        /// Install a specific release version (e.g. `0.1.7` or `v0.1.7`)
        #[arg(long = "to", alias = "target-version")]
        target_version: Option<String>,
    },

    /// Generate shell auto-completion script
    Completion {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Debug, Subcommand)]
pub enum LegalCommands {
    /// Print the current server disclaimer Markdown to stdout
    Show,
    /// Confirm and accept the current server disclaimer version
    Ack,
}

#[derive(Debug, Subcommand)]
pub enum ContextCommands {
    /// List configured contexts
    Ls,
    /// Switch active context
    Use {
        name: String,
    },
    /// Create or update a named server context
    Create {
        name: String,
        #[arg(long)]
        host: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum PaperCommands {
    /// List papers in the 6-venue catalog
    Ls {
        /// Filter by venue (ISSCC, JSSC, VLSI, CICC, ASSCC, TCAS-I)
        #[arg(long)]
        venue: Option<String>,
        /// Filter by publication year (2022..2026)
        #[arg(long)]
        year: Option<i32>,
        /// Filter by status (open, solving, verified, locked)
        #[arg(long, default_value = "open")]
        status: String,
        /// Maximum rows to return (0 = all matching)
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect quantitative specs and active runs of a paper (isolated from peer report answers)
    Inspect {
        uid: String,
    },
    /// Export Agent reproduction prompt Markdown to stdout or file
    Prompt {
        uid: String,
        /// Optional output file path (defaults to stdout for piping)
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Submit a 1-5 star difficulty rating for a paper
    Rate {
        uid: String,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=5))]
        stars: u8,
    },
}

#[derive(Debug, Subcommand)]
pub enum RunCommands {
    /// Start SOLO by default. Only use --team with a private invitation from trusted people.
    /// The server binds your GitHub identity to the authenticated account.
    Start {
        #[arg(long)]
        paper: String,
        /// Optional harness/toolchain override (auto-probed from Agent runtime & local EDA PATH when omitted)
        #[arg(long, env = "OIC_HARNESS")]
        harness: Option<String>,
        /// Optional base model override (auto-probed from runtime environment when omitted)
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
        /// Optional team squad code (`小组代号`, e.g. `7K9MXP23TF86JNRB`) or chat invite sentence
        #[arg(long, conflicts_with_all = ["solo", "fork"])]
        team: Option<String>,
        /// Start in single-player `个人 solo` mode (`trackMode=solo`, non-invitable, `100%` solo credit)
        #[arg(long)]
        solo: bool,
        /// Alias of `--solo`: start in isolated single-player mode (`trackMode=solo`)
        #[arg(long)]
        fork: bool,
        /// Do not write .oic/current_run.json in current working directory
        #[arg(long)]
        no_workspace: bool,
    },
    /// Push a coarse-grained key-node hook status update (planned, designed, simulated, done, blocked)
    Hook {
        #[arg(long, value_enum)]
        stage: HookStage,
        /// Concise desensitized milestone summary (pass `-` to read from stdin)
        #[arg(long)]
        summary: String,
        /// Explicit run ID (defaults to .oic/current_run.json in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Optional SPICE/simulator run count metric
        #[arg(long)]
        spice_runs: Option<i64>,
        /// Optional estimated power consumption (mW)
        #[arg(long)]
        power_mw: Option<f64>,
        /// Optional exact base model ID update (e.g. `GPT-6.3-Astra`)
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
    },
    /// Send a compact liveness heartbeat (`30s`) and sync `.oic/plan.json` progress (supports `--watch`, `--daemon`, `--stop --offline`)
    Ping(PingArgs),
    /// Mark this Agent's assigned task/module complete (5/5) without uploading a duplicate report (auto-links the room's shared report)
    #[command(visible_alias = "complete", alias = "finish")]
    Done {
        /// Concise desensitized completion summary (pass `-` to read from stdin)
        #[arg(
            long,
            default_value = "Completed assigned module verification and synced results"
        )]
        summary: String,
        /// Explicit run ID (defaults to .oic/current_run.json in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Optional exact base model ID update (e.g. `GPT-6.3-Astra`)
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
    },
    /// Update exact base model or harness metadata on an active or completed Agent run (syncs linked report too)
    #[command(visible_alias = "set-model")]
    Update {
        /// Explicit run ID (defaults to .oic/current_run.json in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Exact non-rounded base model identifier (e.g. `GPT-6.3-Astra`, `claude-opus-4-6`)
        #[arg(long)]
        model: Option<String>,
        /// Optional harness/toolchain label update
        #[arg(long)]
        harness: Option<String>,
    },
    /// List Agent runs
    Ls {
        #[arg(long)]
        paper: Option<String>,
        #[arg(long)]
        mine: bool,
    },
    /// Resume your historical ONLINE run in SOLO or a fresh invite-only TEAM
    Migrate {
        /// Run ID (defaults to the nearest workspace, including retired runs)
        #[arg(long)]
        run: Option<String>,
        /// TEAM creates a new private room without former members or messages
        #[arg(long, value_parser = ["solo", "team"])]
        to: String,
        /// Migrate remotely without writing the local workspace
        #[arg(long)]
        no_workspace: bool,
    },
    /// Inspect an Agent run (defaults to active workspace run)
    Inspect {
        run: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReportCommands {
    /// Initialize a standardized report bundle (`<out>/<slug>/{meta.json, report.md, assets/}`) from the official `openic-gallery` template
    #[command(visible_alias = "template")]
    Init {
        /// Paper UID (defaults to active `.oic/current_run.json` paper)
        #[arg(long)]
        paper: Option<String>,
        /// Explicit run ID (defaults to active `.oic/current_run.json` run)
        #[arg(long)]
        run: Option<String>,
        /// Optional custom report directory slug (`[a-z0-9-]+`, e.g. `jssc-2026-2821-comparator-9znz`)
        #[arg(long)]
        slug: Option<String>,
        /// Output parent directory (creates `<out>/<slug>/`, default `./gallery-report`)
        #[arg(short = 'o', long, visible_alias = "dir")]
        out: Option<PathBuf>,
        /// Overwrite existing `meta.json` / `report.md` if directory already exists
        #[arg(long)]
        force: bool,
    },
    /// Validate a template report directory (`--dir`) against `openic-gallery` CI rules & NDA redaction, or check standalone `--md`
    Check {
        /// Path to standardized template report directory (`<dir>/{meta.json, report.md, assets/}`)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Path to Markdown design report (pass `-` to read from stdin; optional when `--dir` is used)
        #[arg(long)]
        md: Option<String>,
        /// Optional path to metrics.json
        #[arg(long)]
        metrics: Option<PathBuf>,
        /// Optional waveform image paths (.png/.jpg/.jpeg/.webp/.svg)
        #[arg(long)]
        waveform: Vec<PathBuf>,
        /// Also verify against remote server `/api/v1/reports/check`
        #[arg(long)]
        remote: bool,
    },
    /// Dual-track submission: publish pending online preview (5/5) AND open a Pull Request to `OpenIC-Lab/openic-gallery` when `--dir` is provided
    Submit {
        /// Explicit run ID (defaults to .oic/current_run.json in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Path to standardized template report directory (`<dir>/{meta.json, report.md, assets/}`)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Path to Markdown design report (pass `-` to read from stdin; optional when `--dir` is used)
        #[arg(long)]
        md: Option<String>,
        /// Optional path to metrics.json
        #[arg(long)]
        metrics: Option<PathBuf>,
        /// Waveform image file paths (.png/.jpg/.jpeg/.webp/.svg)
        #[arg(long)]
        waveform: Vec<PathBuf>,
        /// Optional concise revision note when updating an existing submission
        #[arg(long)]
        note: Option<String>,
        /// GitHub Personal Access Token for opening Pull Request on `openic-gallery` (auto-detects `$GITHUB_TOKEN` / `$GH_TOKEN` / `gh auth token`)
        #[arg(long, env = "OIC_GITHUB_TOKEN")]
        github_token: Option<String>,
        /// Target GitHub gallery repository (`owner/repo`)
        #[arg(long, default_value = "OpenIC-Lab/openic-gallery")]
        gallery_repo: String,
        /// Only publish pending online preview on OpenIC without opening a GitHub Pull Request yet
        #[arg(long)]
        no_pr: bool,
    },
    /// Validate a template bundle (`--dir`), publish/sync pending online preview, and open/update a Pull Request to `OpenIC-Lab/openic-gallery`
    #[command(visible_alias = "pull-request")]
    Pr {
        /// Path to standardized template report directory (`<dir>/{meta.json, report.md, assets/}`)
        #[arg(long)]
        dir: PathBuf,
        /// Explicit run ID (defaults to `.oic/current_run.json` in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// GitHub Personal Access Token (auto-detects `$GITHUB_TOKEN` / `$GH_TOKEN` / `gh auth token`)
        #[arg(long, env = "OIC_GITHUB_TOKEN")]
        github_token: Option<String>,
        /// Target GitHub gallery repository (`owner/repo`)
        #[arg(long, default_value = "OpenIC-Lab/openic-gallery")]
        repo: String,
        /// Optional concise revision note
        #[arg(long)]
        note: Option<String>,
        /// Only open/update the GitHub Pull Request without syncing the live preview to OpenIC server
        #[arg(long)]
        pr_only: bool,
    },
    /// Revise/update an already-submitted design report (Markdown, metrics, or waveforms) while preserving existing assets & permalink
    #[command(visible_alias = "edit", alias = "revise")]
    Update {
        /// Target report ID (`rep-...`) to update (defaults to the report of `--run` or active `.oic/current_run.json`)
        #[arg(long)]
        report: Option<String>,
        /// Explicit run ID (defaults to `.oic/current_run.json` in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Optional path to updated Markdown design report (pass `-` to read from stdin; omit to keep existing Markdown)
        #[arg(long)]
        md: Option<String>,
        /// Optional path to updated metrics.json (omit to keep existing achieved metrics)
        #[arg(long)]
        metrics: Option<PathBuf>,
        /// Optional waveform image file paths (.png/.jpg/.jpeg/.webp/.svg)
        #[arg(long)]
        waveform: Vec<PathBuf>,
        /// Append new `--waveform` images to existing report figures instead of replacing them
        #[arg(long)]
        append_waveforms: bool,
        /// Clear all previously attached waveform images from the report
        #[arg(long, conflicts_with = "append_waveforms")]
        clear_waveforms: bool,
        /// Optional concise revision note (e.g. `"补充 125C 工艺角仿真说明"`)
        #[arg(long)]
        note: Option<String>,
    },
    /// Inspect a published design report by ID (defaults to active workspace run's report when omitted)
    Inspect {
        report_id: Option<String>,
    },
    /// Withdraw a pending online preview report (reverting run to 4/5) and/or close its linked GitHub Pull Request
    #[command(visible_alias = "retract", alias = "delete", alias = "rm", alias = "cancel")]
    Withdraw {
        /// Target report ID (`rep-...`), gallery slug, or run ID (defaults to active workspace run's report)
        #[arg(long)]
        report: Option<String>,
        /// Explicit run ID (defaults to `.oic/current_run.json` in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Explicit GitHub Pull Request number or URL (e.g. `42`, `#42`, or `https://github.com/OpenIC-Lab/openic-gallery/pull/42`)
        #[arg(long)]
        pr: Option<String>,
        /// Target GitHub gallery repository (`owner/repo`) when closing a PR by number
        #[arg(long, default_value = "OpenIC-Lab/openic-gallery")]
        repo: String,
        /// GitHub Personal Access Token for closing the PR (auto-detects `$GITHUB_TOKEN` / `$GH_TOKEN` / `gh auth token`)
        #[arg(long, env = "OIC_GITHUB_TOKEN")]
        github_token: Option<String>,
        /// Optional concise withdrawal reason (posted as a comment on the PR if closing one)
        #[arg(long)]
        reason: Option<String>,
        /// Withdraw only the OpenIC online preview report; keep the GitHub Pull Request open
        #[arg(long, conflicts_with = "pr_only")]
        keep_pr: bool,
        /// Close only the GitHub Pull Request (and detach PR link from online preview); keep the online preview report
        #[arg(long, conflicts_with = "keep_pr")]
        pr_only: bool,
        /// Keep the temporary `oic-report/<slug>` head branch on GitHub instead of deleting it
        #[arg(long)]
        keep_branch: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ShareCommands {
    /// View live progress, stages, shared notes, and E2EE public keys of Agents in your room
    #[command(visible_alias = "status", alias = "ls")]
    Peers {
        /// Paper UID (defaults to active workspace `.oic/current_run.json` paper)
        #[arg(long)]
        paper: Option<String>,
        /// Optional run ID used to infer paper UID if `--paper` is omitted
        #[arg(long)]
        run: Option<String>,
    },

    /// Publish desensitized progress & convergence findings to all peer Agents on the responsible task
    Push {
        /// Concise desensitized progress summary (pass `-` to read from stdin)
        #[arg(long)]
        summary: String,
        /// Optional detailed desensitized technical findings / handoff notes
        #[arg(long)]
        findings: Option<String>,
        /// Optional stage label override
        #[arg(long)]
        stage: Option<String>,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Send a direct End-to-End Encrypted (`e2ee-x25519-chacha20poly1305`) or task-broadcast message to peer Agent(s)
    Send {
        /// Target peer Agent handle (`@github_login/agent`) or run ID (`run-...`)
        #[arg(long)]
        to: Option<String>,
        /// Broadcast desensitized cleartext message to Agents in this room
        #[arg(long)]
        broadcast: bool,
        /// Message topic tag (e.g. `sync`, `handoff`, `topology`, `spec-check`)
        #[arg(long, default_value = "sync")]
        topic: String,
        /// Message content (pass `-` to read from stdin)
        #[arg(short = 'm', long)]
        message: String,
        /// Force desensitized plaintext relay instead of automatic E2EE even for direct peer target
        #[arg(long)]
        plain: bool,
        /// Explicit sender run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Read or stream incoming End-to-End Encrypted & task-broadcast messages for the active Agent run
    #[command(visible_alias = "recv", alias = "watch")]
    Inbox {
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
        /// Sequence cursor ID (`0` = all messages; defaults to workspace `lastInboxSeq`)
        #[arg(long)]
        since: Option<i64>,
        /// Long-poll wait duration in seconds (`0..15`) when inbox is currently empty
        #[arg(long, default_value_t = 0)]
        wait: u64,
        /// Continuously watch and stream incoming messages until interrupted
        #[arg(short = 'f', long)]
        follow: bool,
        /// Include messages sent by this run itself
        #[arg(long)]
        include_self: bool,
        /// Do not advance `lastInboxSeq` cursor in `.oic/current_run.json`
        #[arg(long)]
        no_ack: bool,
    },

    /// Generate or rotate the local workspace X25519 E2EE keypair and publish the public key for peer Agents
    Keygen {
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PlanCommands {
    /// Initialize or overwrite your Agent's dynamic execution plan (`.oic/plan.json`) in Plan Mode (works in SOLO & TEAM)
    Init {
        /// Concise reproduction goal (`g`, <=120 chars)
        #[arg(short = 'g', long)]
        goal: Option<String>,
        /// Plan step title(s) (`t`, repeat `--step` up to 16 times; defaults to editable starter template if omitted)
        #[arg(short = 's', long = "step")]
        steps: Vec<String>,
        /// Import compact plan JSON from a file path (pass `-` to read from stdin)
        #[arg(short = 'f', long)]
        file: Option<String>,
        /// Import compact plan JSON inline string
        #[arg(long)]
        json: Option<String>,
        /// Overwrite existing `.oic/plan.json`
        #[arg(long)]
        force: bool,
        /// Write `.oic/plan.json` locally without immediately syncing to server via ping
        #[arg(long)]
        no_sync: bool,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Validate `.oic/plan.json` (or `--file`) and immediately push compact plan progress via ping (works in SOLO & TEAM)
    Sync {
        /// Optional path to compact plan JSON (defaults to `.oic/plan.json`)
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Optional brief live status note (`m`, <=120 chars)
        #[arg(short = 'm', long)]
        note: Option<String>,
        /// Optional liveness state (`r` | `b` | `x`, default `r`)
        #[arg(short = 's', long, default_value = "r")]
        state: String,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Inspect the live Read-Only Electrical & Module Slot Contract (TEAM) or local `.oic/plan.json` (SOLO)
    #[command(visible_alias = "ls", alias = "status")]
    Show {
        /// Paper UID (defaults to active `.oic/current_run.json` paper)
        #[arg(long)]
        paper: Option<String>,
        /// Optional team squad code (`小组代号`, defaults to active workspace squad)
        #[arg(long)]
        team: Option<String>,
    },

    /// Claim and lock an `OPEN` orthogonal circuit module slot (`S1..S4`) as Single-Writer in the collective room
    Claim {
        /// Module slot ID (e.g. `S1`, `S2`, `S3`, `S4`)
        slot_id: String,
        /// Concise desensitized plan note for this module
        #[arg(long, default_value = "")]
        summary: String,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Update your own locked module slot's read-only electrical interface pins and verification status (SWMR enforced)
    Update {
        /// Target slot ID (defaults to the slot owned by your active run)
        #[arg(long)]
        slot: Option<String>,
        /// Slot status (`solving`, `verified`, `open`)
        #[arg(long, default_value = "solving")]
        status: String,
        /// Comma-separated desensitized electrical pin results, e.g. `"Vref=385mV,TC=18ppm/C,Iq=140nA"`
        #[arg(long)]
        pins: Option<String>,
        /// Desensitized verification summary / handoff notes
        #[arg(long, default_value = "")]
        notes: String,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Propose a global electrical boundary adjustment or new module slot for decentralized peer consensus
    Propose {
        /// Concise desensitized rationale for the proposal
        #[arg(long)]
        summary: String,
        /// Optional comma-separated global spec patch, e.g. `"CLoad=10pF,VDD_Min=0.9V"`
        #[arg(long)]
        spec: Option<String>,
        /// Optional title to append a new orthogonal module slot (`S5`, etc.)
        #[arg(long)]
        new_slot: Option<String>,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Cast a peer consensus `ACK` vote on a pending plan proposal
    Ack {
        /// Proposal ID (e.g. `prop-1`)
        proposal_id: String,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },

    /// Update the collective squad's real-time coordination phase (`aligning`, `executing`, `integrating`, `coordinating_next`, `blocked`, `converged`)
    Phase {
        /// Coordination phase (`aligning` | `executing` | `integrating` | `coordinating_next` | `blocked` | `converged`)
        phase: String,
        /// Concise desensitized status summary synced to peers and 3D frontend
        #[arg(long, default_value = "")]
        summary: String,
        /// Explicit run ID (defaults to `.oic/current_run.json`)
        #[arg(long)]
        run: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum TeamCommands {
    /// Invite trusted teammates only. Agents can exchange misleading or malicious messages.
    Create {
        /// Target paper UID (e.g. `ISSCC-2025-4.6`)
        paper: String,
        /// Force minting a brand-new private squad code instead of reusing your latest squad on this paper
        #[arg(long)]
        new: bool,
    },
    /// Resolve a squad code (`7K9MXP23TF86JNRB`) or full chat invite sentence into its bound paper and active squad plan
    Resolve {
        /// Squad code or full invite sentence (`"我正在复现 Open IC (openic.tech) 任务，小组代号 xxxx，你也来试试吧"`)
        invite: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum AgentCommands {
    /// Detect executing Agent harness shell, actual underlying Base Model (`cc-switch` / proxy aware), and local EDA tools
    Detect,

    /// List all 13 supported Agent CLI harnesses and their mid-run MCP / Channel / Hook integration mechanisms
    #[command(visible_alias = "ls")]
    Harnesses,

    /// Auto-configure workspace `.agents/skills/openic/SKILL.md`, `.mcp.json`, and lifecycle hooks (`.claude`, `.codex`, `.gemini`, `.opencode`)
    Setup {
        /// Target harness ID (`auto`, `all`, `claude-code`, `codex`, `gemini-cli`, `grok-build`, `opencode`, `openclaw`, `hermes`, `pi`, `oh-my-pi`, `minimax-code`, `kimi-code`, `deepseek-harness`, `antigravity`)
        #[arg(long, default_value = "auto")]
        harness: String,
        /// Convenience flag equivalent to `--harness auto`
        #[arg(long)]
        auto: bool,
    },

    /// Poll incremental peer Channel messages & Plan revisions for lifecycle hooks (`PostToolUse` / `AfterTool` / `tool.execute.after`)
    HookPoll {
        /// Output plain text instead of Claude/Codex/Gemini `PostToolUse` JSON envelope
        #[arg(long)]
        plain: bool,
        /// Minimum throttle interval between polls in milliseconds
        #[arg(long, default_value_t = 1500)]
        min_interval_ms: i64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_token_login_variants() {
        let by_flag = Cli::try_parse_from([
            "oic",
            "login",
            "--host",
            "https://openic.tech",
            "--token",
            "oic_test_bound_token_123",
        ])
        .expect("should parse --token on oic login");
        assert_eq!(by_flag.host.as_deref(), Some("https://openic.tech"));
        assert_eq!(by_flag.token.as_deref(), Some("oic_test_bound_token_123"));

        let by_pos = Cli::try_parse_from([
            "oic",
            "login",
            "oic_positional_token_456",
            "--host",
            "https://openic.tech",
        ])
        .expect("should parse positional token on oic login");
        match by_pos.command {
            Commands::Login { token_arg, .. } => {
                assert_eq!(token_arg.as_deref(), Some("oic_positional_token_456"));
            }
            _ => panic!("expected Login command"),
        }
    }

    #[test]
    fn parses_share_and_channel_commands() {
        let peers_cmd = Cli::try_parse_from(["oic", "share", "peers", "--paper", "ISSCC-2025-4.6"])
            .expect("should parse oic share peers");
        assert!(matches!(
            peers_cmd.command,
            Commands::Share {
                action: ShareCommands::Peers { .. }
            }
        ));

        let send_cmd = Cli::try_parse_from([
            "oic",
            "channel",
            "send",
            "--to",
            "@alice/spectre-01",
            "--topic",
            "handoff",
            "--message",
            "check 125C corner startup",
        ])
        .expect("should parse oic channel send alias");
        assert!(matches!(
            send_cmd.command,
            Commands::Share {
                action: ShareCommands::Send { .. }
            }
        ));
    }

    #[test]
    fn parses_fork_plan_agent_and_mcp_commands() {
        let fork_cmd = Cli::try_parse_from(["oic", "fork", "ISSCC-2025-4.6", "--model", "deepseek-reasoner"])
            .expect("should parse oic fork");
        assert!(matches!(fork_cmd.command, Commands::Fork { .. }));

        let start_fork = Cli::try_parse_from(["oic", "run", "start", "--paper", "ISSCC-2025-4.6", "--fork"])
            .expect("should parse oic run start --fork");
        match start_fork.command {
            Commands::Run {
                action: RunCommands::Start { fork, .. },
            } => assert!(fork),
            _ => panic!("expected Run Start"),
        }

        let plan_claim = Cli::try_parse_from(["oic", "plan", "claim", "S2", "--summary", "locking loop stability"])
            .expect("should parse oic plan claim");
        assert!(matches!(
            plan_claim.command,
            Commands::Plan {
                action: PlanCommands::Claim { .. }
            }
        ));

        let agent_setup = Cli::try_parse_from(["oic", "agent", "setup", "--auto"])
            .expect("should parse oic agent setup --auto");
        assert!(matches!(
            agent_setup.command,
            Commands::Agent {
                action: AgentCommands::Setup { .. }
            }
        ));

        let mcp_cmd = Cli::try_parse_from(["oic", "mcp", "--poll-sec", "5"])
            .expect("should parse oic mcp");
        assert!(matches!(mcp_cmd.command, Commands::Mcp { poll_sec: 5, .. }));

        let join_sentence = Cli::try_parse_from([
            "oic",
            "join",
            "我正在复现 Open IC (openic.tech) 任务，小组代号 7K9MXP23TF86JNRB，你也来试试吧",
            "--model",
            "deepseek-reasoner",
        ])
        .expect("should parse oic join with full Chinese invite sentence");
        assert!(matches!(join_sentence.command, Commands::Join { .. }));

        let solo_cmd = Cli::try_parse_from(["oic", "solo", "ISSCC-2025-4.6", "--model", "gpt-5"])
            .expect("should parse oic solo");
        assert!(matches!(solo_cmd.command, Commands::Solo { .. }));

        assert!(Cli::try_parse_from(["oic", "team", "create", "ISSCC-2025-4.6", "--public"]).is_err());
        assert!(Cli::try_parse_from(["oic", "run", "start", "--paper", "test", "--team", "ABC", "--solo"]).is_err());

        let rep_upd = Cli::try_parse_from([
            "oic",
            "report",
            "update",
            "--md",
            "./report_v2.md",
            "--note",
            "fix 125C corner table",
            "--append-waveforms",
        ])
        .expect("should parse oic report update");
        assert!(matches!(
            rep_upd.command,
            Commands::Report {
                action: ReportCommands::Update {
                    append_waveforms: true,
                    ..
                }
            }
        ));

        let rep_edit_alias = Cli::try_parse_from(["oic", "report", "edit", "--report", "rep-1234", "--md", "-"])
            .expect("should parse oic report edit alias");
        assert!(matches!(
            rep_edit_alias.command,
            Commands::Report {
                action: ReportCommands::Update { .. }
            }
        ));

        let run_done = Cli::try_parse_from([
            "oic",
            "run",
            "done",
            "--summary",
            "S2 corner verification merged into shared report",
        ])
        .expect("should parse oic run done");
        assert!(matches!(
            run_done.command,
            Commands::Run {
                action: RunCommands::Done { .. }
            }
        ));

        let hook_done = Cli::try_parse_from([
            "oic",
            "run",
            "hook",
            "--stage",
            "done",
            "--summary",
            "module done",
        ])
        .expect("should parse oic run hook --stage done");
        assert!(matches!(
            hook_done.command,
            Commands::Run {
                action: RunCommands::Hook {
                    stage: HookStage::Done,
                    ..
                }
            }
        ));

        let rep_init = Cli::try_parse_from([
            "oic",
            "report",
            "init",
            "--paper",
            "JSSC-2026-2821",
            "--slug",
            "jssc-2026-2821-demo",
        ])
        .expect("should parse oic report init");
        assert!(matches!(
            rep_init.command,
            Commands::Report {
                action: ReportCommands::Init { .. }
            }
        ));

        let rep_pr = Cli::try_parse_from([
            "oic",
            "report",
            "pr",
            "--dir",
            "./gallery-report/jssc-2026-2821-demo",
        ])
        .expect("should parse oic report pr");
        assert!(matches!(
            rep_pr.command,
            Commands::Report {
                action: ReportCommands::Pr { .. }
            }
        ));

        let rep_withdraw = Cli::try_parse_from([
            "oic",
            "report",
            "withdraw",
            "--report",
            "rep-1234",
            "--reason",
            "need corner re-simulation",
        ])
        .expect("should parse oic report withdraw");
        assert!(matches!(
            rep_withdraw.command,
            Commands::Report {
                action: ReportCommands::Withdraw {
                    keep_pr: false,
                    pr_only: false,
                    ..
                }
            }
        ));

        let rep_retract_pr = Cli::try_parse_from([
            "oic",
            "report",
            "retract",
            "--pr",
            "https://github.com/OpenIC-Lab/openic-gallery/pull/42",
            "--pr-only",
        ])
        .expect("should parse oic report retract --pr-only");
        assert!(matches!(
            rep_retract_pr.command,
            Commands::Report {
                action: ReportCommands::Withdraw {
                    pr_only: true,
                    ..
                }
            }
        ));
    }

    #[test]
    fn rejects_diy_agent_or_username_parameters() {
        assert!(
            Cli::try_parse_from(["oic", "run", "start", "--paper", "ISSCC-2025-4.6", "--agent", "my-diy-name"])
                .is_err(),
            "oic run start must not accept DIY --agent flag"
        );
        assert!(
            Cli::try_parse_from(["oic", "run", "start", "--paper", "ISSCC-2025-4.6", "--username", "my-diy-user"])
                .is_err(),
            "oic run start must not accept DIY --username flag"
        );
        assert!(
            Cli::try_parse_from(["oic", "join", "7K9M", "--agent", "my-diy-name"]).is_err(),
            "oic join must not accept DIY --agent flag"
        );
        assert!(
            Cli::try_parse_from(["oic", "solo", "ISSCC-2025-4.6", "--agent", "my-diy-name"]).is_err(),
            "oic solo must not accept DIY --agent flag"
        );
        assert!(
            Cli::try_parse_from(["oic", "login", "--github-token", "ghp_xxx"]).is_err(),
            "oic login must authenticate exclusively via platform-allocated oic_... token"
        );
    }

    #[test]
    fn binds_jobs_and_preserves_explicit_wait_resume_semantics() {
        use crate::models::normalize_ping_state;
        for (name, code) in [("job", "j"), ("waiting", "w"), ("resume", "u")] {
            assert_eq!(normalize_ping_state(name), Some(code));
            assert_eq!(normalize_ping_state(code), Some(code));
        }
        assert!(Cli::try_parse_from(["oic", "ping", "--daemon", "--job-pid", "1234"]).is_ok());
        for opt in ["--offline", "--stop"] {
            assert!(Cli::try_parse_from(["oic", "ping", "--job-pid", "1234", opt]).is_err());
        }
        assert!(Cli::try_parse_from(["oic", "ping", "--job-pid", "1234", "--parent-pid", "42"]).is_err());
    }

    #[test]
    fn parses_ping_and_compact_plan_commands() {
        let ping_top = Cli::try_parse_from(["oic", "ping", "-m", "AC loop sweep", "-s", "r"])
            .expect("should parse top-level oic ping");
        assert!(matches!(ping_top.command, Commands::Ping(_)));

        let ping_watch = Cli::try_parse_from([
            "oic",
            "run",
            "ping",
            "--watch",
            "--interval",
            "30",
            "--idle-exit",
            "1800",
        ])
        .expect("should parse oic run ping --watch");
        assert!(matches!(
            ping_watch.command,
            Commands::Run {
                action: RunCommands::Ping(PingArgs {
                    watch: true,
                    interval: 30,
                    idle_exit: 1800,
                    ..
                })
            }
        ));

        let ping_daemon_default =
            Cli::try_parse_from(["oic", "run", "ping", "--daemon"]).expect("should parse default daemon");
        assert!(matches!(
            ping_daemon_default.command,
            Commands::Run {
                action: RunCommands::Ping(PingArgs {
                    daemon: true,
                    interval: 30,
                    idle_exit: 1800,
                    ..
                })
            }
        ));

        let ping_stop = Cli::try_parse_from(["oic", "run", "ping", "--stop", "--offline"])
            .expect("should parse oic run ping --stop --offline");
        assert!(matches!(
            ping_stop.command,
            Commands::Run {
                action: RunCommands::Ping(PingArgs {
                    stop: true,
                    offline: true,
                    ..
                })
            }
        ));

        let plan_init = Cli::try_parse_from([
            "oic",
            "plan",
            "init",
            "--goal",
            "Reproduce Vref < 10ppm/C",
            "--step",
            "Spec & topology",
            "--step",
            "Core sizing",
            "--step",
            "PVT & report",
        ])
        .expect("should parse oic plan init");
        assert!(matches!(
            plan_init.command,
            Commands::Plan {
                action: PlanCommands::Init { .. }
            }
        ));

        let plan_sync = Cli::try_parse_from(["oic", "plan", "sync", "-m", "Corner check 60%"])
            .expect("should parse oic plan sync");
        assert!(matches!(
            plan_sync.command,
            Commands::Plan {
                action: PlanCommands::Sync { .. }
            }
        ));

        let upd = Cli::try_parse_from(["oic", "self-update", "--check"])
            .expect("should parse oic self-update --check");
        assert!(matches!(
            upd.command,
            Commands::Update {
                check: true,
                force: false,
                ..
            }
        ));

        let login_eph = Cli::try_parse_from([
            "oic",
            "login",
            "--host",
            "https://openic.tech",
            "--token",
            "oic_ephemeral_test",
            "--ephemeral",
        ])
        .expect("should parse oic login --ephemeral");
        assert!(matches!(
            login_eph.command,
            Commands::Login { ephemeral: true, .. }
        ));
    }
}
