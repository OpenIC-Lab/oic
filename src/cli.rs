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
    /// Auto-exit `--watch`/`--daemon` after N idle seconds with no workspace/plan changes (`0` disables, default `18000`)
    #[arg(long, default_value_t = 18000)]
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

    /// Create and sync your execution plan (SOLO or TEAM) and manage TEAM module contracts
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

    /// Check a report locally or register links to your own public GitHub repository
    Report {
        #[command(subcommand)]
        action: ReportCommands,
    },

    /// Package, validate, and publish open-source IC projects directly to OpenIC ChipHub (independent of leaderboard runs)
    #[command(visible_alias = "chiphub")]
    Design {
        #[command(subcommand)]
        action: DesignCommands,
    },

    /// OpenIC ChipViewer native schematic JSON (`*.sch.json`) specification and local LVS/schema verification
    #[command(visible_alias = "sch")]
    Schematic {
        #[command(subcommand)]
        action: SchematicCommands,
    },

    /// OpenIC Bench — standardized multi-suite IC benchmarks (Ramanujan, AnalogPortingBench, and hosted community suites)
    #[command(visible_alias = "ramanujan", alias = "rmj")]
    Bench {
        #[command(subcommand)]
        action: BenchCommands,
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
    /// Optionally record a milestone. Use `oic plan sync` to update execution progress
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
    /// Close this run and link the shared report. Sync actual steps first with `oic plan sync`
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
    /// Create a local Markdown report and an assets directory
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
        /// Overwrite an existing report.md
        #[arg(long)]
        force: bool,
    },
    /// Check local Markdown and filenames. Files stay on this computer
    Check {
        /// Directory containing report.md and optionally assets/ and legacy meta.json
        #[arg(long, conflicts_with_all = ["md","metrics","waveform"])]
        dir: Option<PathBuf>,
        /// Markdown file, or - for stdin
        #[arg(long)]
        md: Option<String>,
        /// Optional metrics JSON to scan locally
        #[arg(long)]
        metrics: Option<PathBuf>,
        /// Optional figure filenames to scan locally
        #[arg(long)]
        waveform: Vec<PathBuf>,
        /// Allow open-source PDK schematics/layouts/waveforms (still hard-blocks commercial PDKs, host paths, secrets, and XSS/prompt injection)
        #[arg(long)]
        open_pdk: bool,
        #[arg(long, hide = true)]
        remote: bool,
    },
    /// Submit your GitHub links for review. First sync the real steps with oic plan sync
    Submit {
        /// Run ID (defaults to active workspace)
        #[arg(long)]
        run: Option<String>,
        #[command(flatten)]
        links: crate::report::ReportLinks,
    },
    /// Report PRs have been retired. Use oic report submit --url <permalink>
    #[command(hide = true, alias = "pull-request")]
    Pr {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        run: Option<String>,
    },
    /// Replace all links. Omit a design URL to remove it. Changes require a fresh review
    #[command(visible_alias = "edit", alias = "revise")]
    Update {
        /// OpenIC report ID (rep-...)
        #[arg(long)]
        report: String,
        #[command(flatten)]
        links: crate::report::ReportLinks,
    },
    /// Inspect a published design report by ID (defaults to active workspace run's report when omitted)
    Inspect {
        report_id: Option<String>,
    },
    /// Withdraw a report from OpenIC. Your repository and plan steps stay unchanged
    #[command(visible_alias = "retract", alias = "delete", alias = "rm", alias = "cancel")]
    Withdraw {
        /// OpenIC report ID, legacy slug or run ID
        #[arg(long, conflicts_with = "run")]
        report: Option<String>,
        /// Run ID (defaults to active workspace)
        #[arg(long)]
        run: Option<String>,
        /// Optional short withdrawal reason
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DesignCommands {
    /// Scan the local IC project directory and scaffold a ChipHub V2 `openic.design.json` (non-destructive)
    Init {
        /// Project root directory (defaults to current directory)
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Optional lowercase manifest ID (`[a-z][a-z0-9._-]*`)
        #[arg(long)]
        id: Option<String>,
        /// Optional display name
        #[arg(long)]
        name: Option<String>,
        /// Design domain (`analog`, `mixed`, `digital`, `rf`, `memory`, `stdcell`, `photonics`)
        #[arg(long)]
        kind: Option<String>,
        /// Open-source process/PDK name (e.g. `SKY130A`, `IHP SG13G2`, `OpenPDK mock180`)
        #[arg(long)]
        process: Option<String>,
        /// Explicit SPDX open-source license (e.g. `Apache-2.0`, `MIT`, `CERN-OHL-S-2.0`)
        #[arg(long)]
        license: Option<String>,
        /// Top entry cell/module name
        #[arg(long)]
        entry: Option<String>,
        /// Write to `.openic/designs/<id>/openic.design.json` (for multi-design mono-repos)
        #[arg(long)]
        mono: bool,
        /// Also scaffold `.openic/challenge/spec.yaml` and `.openic/challenge/TASK.md` for in-page community challenges
        #[arg(long)]
        with_challenge: bool,
        /// Optional target challenge/paper UID this design solves (auto-detected from `.oic/current_run.json` when omitted)
        #[arg(long = "solves")]
        solves_challenge: Option<String>,
        /// Overwrite an existing `openic.design.json`
        #[arg(long)]
        force: bool,
    },

    /// Validate `openic.design.json` locally (V2 schema, DAG hierarchy, exact-case files, zero symlinks/LFS, commercial PDK redaction, Git push status)
    Check {
        /// Path to `openic.design.json` (defaults to `./openic.design.json`)
        #[arg(default_value = "openic.design.json")]
        manifest: PathBuf,
        /// Repository root directory (defaults to current directory)
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },

    /// Publish or update your pushed GitHub open-source IC project on OpenIC ChipHub (auto-reads local git origin + 40-char HEAD SHA)
    Publish {
        /// Path to `openic.design.json` (defaults to `./openic.design.json`)
        #[arg(default_value = "openic.design.json")]
        manifest: PathBuf,
        /// Repository root directory (defaults to current directory)
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Explicit GitHub commit tree URL (`https://github.com/<login>/<repo>/tree/<40-sha>[/<subpath>]`; auto-inferred from git when omitted)
        #[arg(long)]
        repo_url: Option<String>,
        /// Optional target challenge/paper UID this design solves
        #[arg(long = "solves")]
        solves_challenge: Option<String>,
        /// Allow publishing even if local git working tree has uncommitted edits (make sure the target commit SHA is already pushed!)
        #[arg(long)]
        allow_dirty: bool,
    },

    /// List published ChipHub community designs (`--mine` for your own designs)
    Ls {
        /// Show only designs published by the currently authenticated GitHub user
        #[arg(long)]
        mine: bool,
    },

    /// Inspect a published ChipHub community design by ID (`chub-...`) or manifest ID
    Inspect {
        id: String,
    },

    /// Withdraw your published design from ChipHub (your GitHub repository remains untouched)
    #[command(visible_alias = "rm", alias = "retract")]
    Withdraw {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum SchematicCommands {
    /// Print the official OpenIC ChipViewer Schematic JSON (`*.sch.json`) specification & Virtuoso drawing rules for AI Agents
    Spec,

    /// Validate a ChipViewer schematic JSON (`*.sch.json`) locally (schema, embedded pdkStyle, hit-boxes, redaction, and optional netlist subcircuit coverage)
    Check {
        /// Path to the schematic JSON file (e.g. `schematics/top.sch.json`)
        file: PathBuf,
        /// Optional SPICE/Spectre netlist file(s) to cross-check subcircuit coverage
        #[arg(short = 'n', long = "netlist")]
        netlists: Vec<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum BenchCommands {
    /// List standardized benchmark suites hosted or indexed on OpenIC Bench
    Suites {
        /// Optional filter by hosting mode (`hosted` | `external`)
        #[arg(long)]
        mode: Option<String>,
    },

    /// List benchmark tasks across hosted suites (`ramanujan`, `analog-port`, ...) and tracks
    #[command(visible_alias = "list")]
    Ls {
        /// Filter by suite slug (e.g. `ramanujan`, `analog-port`)
        #[arg(long)]
        suite: Option<String>,
        /// Filter by track (`analog`, `digital`, `rf`)
        #[arg(long)]
        track: Option<String>,
    },

    /// Inspect a benchmark problem specification, ports, metrics, and official Docker image
    Inspect {
        problem_id: String,
    },

    /// Start a timed benchmark exam (records session baseline, writes read-only TASK.md + standardized TB)
    #[command(visible_alias = "init")]
    Start {
        /// Problem ID (e.g. `RMJ-ANA-001`, `RMJ-PORT-001`, `RMJ-DIG-002`, `RMJ-RF-001`)
        problem_id: String,
        /// Thinking/time budget tier (`instant` | `standard` | `extended` | `deep`)
        #[arg(long, default_value = "standard")]
        tier: String,
        /// Request a server-seeded perturbed PDK corner / frequency variant (anti-memorization)
        #[arg(long)]
        perturbed: bool,
        /// Local verification engine (`auto` | `docker` | `in-container` | `commercial-openpdk`)
        #[arg(long, default_value = "auto")]
        engine: String,
        /// Optional output workspace directory (defaults to current directory)
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// Optional harness label override
        #[arg(long, env = "OIC_HARNESS")]
        harness: Option<String>,
        /// Optional model ID override
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
    },

    /// Audit the local Agent session transcript since exam start (verifies 0 simulator calls & single turn)
    Audit,

    /// Gate 0 pure-static syntax, port contract & redaction preflight (zero simulation calls)
    Check {
        /// Path to the circuit file (`dut.sp` or `dut.v`) to preflight against the active exam
        dut: PathBuf,
    },

    /// Commit-Before-Verify: audit local session, seal DUT SHA-256 on server, run 1-pass Docker/OpenPDK check, and submit verdict
    Submit {
        /// Path to the circuit file (`dut.sp` or `dut.v`); optional if `--infeasible` is specified
        dut: Option<PathBuf>,
        /// Path to canonical GDSII layout file (`dut.gds`) for full-flow porting tasks (`.mag` is rejected; export via `gds write dut.gds`)
        #[arg(long)]
        layout: Option<PathBuf>,
        /// Declare the target specification physically infeasible with a concise closed-form derivation (>= 24 chars)
        #[arg(long)]
        infeasible: Option<String>,
        /// Verification engine override (`auto` | `docker` | `in-container` | `commercial-openpdk`)
        #[arg(long)]
        engine: Option<String>,
        /// Optional path to local `ted-team/openpdk` clone (when using `--engine commercial-openpdk`)
        #[arg(long, env = "OPENPDK_DIR")]
        openpdk_dir: Option<PathBuf>,
        /// Optional model name override if local session transcript is unavailable
        #[arg(long, env = "OIC_MODEL")]
        model: Option<String>,
    },

    /// View the live OpenIC Bench leaderboard (filterable by suite, track, tier, perturbation)
    #[command(visible_alias = "lb", alias = "rank")]
    Leaderboard {
        /// Filter by suite slug (e.g. `ramanujan`, `analog-port`)
        #[arg(long)]
        suite: Option<String>,
        #[arg(long)]
        track: Option<String>,
        #[arg(long)]
        tier: Option<String>,
        #[arg(long)]
        perturbed: bool,
        #[arg(long)]
        verified: bool,
    },

    /// Independently replay any completed open-PDK exam inside the official OpenIC Docker image
    Replay {
        exam_id: String,
    },

    /// Scaffold an `openic.bench.json` manifest to publish or index your team's benchmark on OpenIC Bench
    #[command(name = "manifest-init")]
    ManifestInit {
        /// Lowercase suite slug (`[a-z0-9-]+`, e.g. `my-lab-rf-bench`)
        #[arg(long, default_value = "my-ic-bench")]
        slug: String,
        /// Human-readable benchmark name
        #[arg(long, default_value = "My IC Benchmark")]
        name: String,
        /// Hosting mode (`hosted` for Docker grader + native leaderboard, or `external` for catalog index)
        #[arg(long, default_value = "hosted", value_parser = ["hosted", "external"])]
        mode: String,
        /// Output manifest path (defaults to `./openic.bench.json`)
        #[arg(short = 'o', long, default_value = "openic.bench.json")]
        out: PathBuf,
        /// Overwrite existing file
        #[arg(long)]
        force: bool,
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

    /// Auto-configure workspace `.agents/skills/openic/SKILL.md`, `.mcp.json`, lifecycle hooks, and user-global OpenIC Agent Skill
    Setup {
        /// Target harness ID (`auto`, `all`, `claude-code`, `codex`, `gemini-cli`, `grok-build`, `opencode`, `openclaw`, `hermes`, `pi`, `oh-my-pi`, `minimax-code`, `kimi-code`, `deepseek-harness`, `antigravity`)
        #[arg(long, default_value = "auto")]
        harness: String,
        /// Convenience flag equivalent to `--harness auto`
        #[arg(long)]
        auto: bool,
        /// Install/refresh ONLY user-global OpenIC Agent Skill (`~/.agents/skills/openic/SKILL.md` + detected `~/.claude`, `~/.codex`, `~/.gemini`) without creating workspace `.mcp.json` or hooks
        #[arg(long)]
        global: bool,
        /// Skip updating user-global skill directories when configuring a workspace
        #[arg(long, conflicts_with = "global")]
        no_global: bool,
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

    /// Report harness lifecycle wait/resume events (`Notification`, `PermissionRequest`, `Stop`, `UserPromptSubmit`)
    HookEvent {
        /// Lifecycle event name: `waiting`, `permission`, `notification`, `stop`, `resume`, `prompt`
        #[arg(long)]
        event: String,
        /// Optional concise desensitized note describing why the Agent paused
        #[arg(short = 'm', long)]
        note: Option<String>,
        /// Dispatch local desktop notification (macOS/Linux) and optional `OIC_NOTIFY_WEBHOOK` alert
        #[arg(long)]
        notify: bool,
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
                action: AgentCommands::Setup { auto: true, global: false, .. }
            }
        ));

        let agent_setup_global = Cli::try_parse_from(["oic", "agent", "setup", "--global"])
            .expect("should parse oic agent setup --global");
        assert!(matches!(
            agent_setup_global.command,
            Commands::Agent {
                action: AgentCommands::Setup { global: true, .. }
            }
        ));
        assert!(Cli::try_parse_from(["oic", "agent", "setup", "--global", "--no-global"]).is_err());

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

        let url = "https://github.com/alice/vga/blob/0123456789abcdef0123456789abcdef01234567/report.md";
        let rep_submit = Cli::try_parse_from(["oic", "report", "submit", "--url", url, "--layout-url", url]).unwrap();
        assert!(matches!(rep_submit.command, Commands::Report { action: ReportCommands::Submit { .. } }));
        for cmd in ["update", "edit"] {
            let parsed = Cli::try_parse_from(["oic", "report", cmd, "--report", "rep-test", "--url", url]).unwrap();
            assert!(matches!(parsed.command, Commands::Report { action: ReportCommands::Update { .. } }));
        }
        assert!(Cli::try_parse_from(["oic", "report", "submit", "--md", "body.md"]).is_err());
        assert!(Cli::try_parse_from(["oic", "report", "submit", "--url", url, "--github-token", "secret"]).is_err());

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

        let rep_withdraw = Cli::try_parse_from(["oic", "report", "withdraw", "--report", "rep-1234"]).unwrap();
        assert!(matches!(rep_withdraw.command, Commands::Report { action: ReportCommands::Withdraw { .. } }));
        assert!(Cli::try_parse_from(["oic", "report", "withdraw", "--pr-only"]).is_err());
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
            "18000",
        ])
        .expect("should parse oic run ping --watch");
        assert!(matches!(
            ping_watch.command,
            Commands::Run {
                action: RunCommands::Ping(PingArgs {
                    watch: true,
                    interval: 30,
                    idle_exit: 18000,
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
                    idle_exit: 18000,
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

        let hook_ev = Cli::try_parse_from([
            "oic",
            "agent",
            "hook-event",
            "--event",
            "permission",
            "--notify",
        ])
        .expect("should parse oic agent hook-event");
        assert!(matches!(
            hook_ev.command,
            Commands::Agent {
                action: AgentCommands::HookEvent {
                    notify: true,
                    ..
                }
            }
        ));

        let rmj_inf = Cli::try_parse_from([
            "oic",
            "ramanujan",
            "submit",
            "--infeasible",
            "Weak-inversion Vt*ln(20) bound proves Vmin >= 35.5mV > 32mV target",
        ])
        .expect("should parse backward-compatible oic ramanujan submit --infeasible");
        assert!(matches!(
            rmj_inf.command,
            Commands::Bench {
                action: BenchCommands::Submit {
                    dut: None,
                    infeasible: Some(_),
                    ..
                }
            }
        ));

        let rmj_chk = Cli::try_parse_from(["oic", "ramanujan", "check", "dut.sp"])
            .expect("should parse backward-compatible oic ramanujan check");
        assert!(matches!(
            rmj_chk.command,
            Commands::Bench {
                action: BenchCommands::Check { .. }
            }
        ));

        let bench_suites = Cli::try_parse_from(["oic", "bench", "suites", "--mode", "hosted"])
            .expect("should parse oic bench suites");
        assert!(matches!(
            bench_suites.command,
            Commands::Bench {
                action: BenchCommands::Suites { mode: Some(_) }
            }
        ));

        let bench_ls = Cli::try_parse_from(["oic", "bench", "list", "--suite", "analog-port"])
            .expect("should parse oic bench list --suite analog-port");
        assert!(matches!(
            bench_ls.command,
            Commands::Bench {
                action: BenchCommands::Ls { suite: Some(_), .. }
            }
        ));

        let bench_port_submit = Cli::try_parse_from([
            "oic",
            "bench",
            "submit",
            "dut.sp",
            "--layout",
            "dut.gds",
            "--engine",
            "in-container",
        ])
        .expect("should parse oic bench submit --layout dut.gds");
        assert!(matches!(
            bench_port_submit.command,
            Commands::Bench {
                action: BenchCommands::Submit {
                    dut: Some(_),
                    layout: Some(_),
                    engine: Some(_),
                    ..
                }
            }
        ));

        let bench_manifest = Cli::try_parse_from(["oic", "bench", "manifest-init", "--slug", "lab-rf", "--mode", "external"])
            .expect("should parse oic bench manifest-init");
        assert!(matches!(
            bench_manifest.command,
            Commands::Bench {
                action: BenchCommands::ManifestInit { .. }
            }
        ));
    }
}
