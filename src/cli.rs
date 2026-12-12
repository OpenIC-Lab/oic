use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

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
    Blocked,
}

impl HookStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            HookStage::Planned => "planned",
            HookStage::Designed => "designed",
            HookStage::Simulated => "simulated",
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
    /// Authenticate with OpenIC server using GitHub credentials or an OpenIC token
    Login {
        /// GitHub Personal Access Token / `gh auth token` (pass `-` to read from stdin)
        #[arg(long, env = "GITHUB_TOKEN")]
        github_token: Option<String>,

        /// Pre-issued OpenIC session token `oic_...` (pass `-` to read from stdin)
        #[arg(long)]
        session_token: Option<String>,

        /// Authenticate via interactive GitHub OAuth Device Flow
        #[arg(long)]
        device: bool,

        /// Confirm and accept the latest OpenIC NDA & desensitization disclaimer
        #[arg(long)]
        accept_disclaimer: bool,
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

    /// Pre-check desensitization locally or submit final Markdown design report & waveforms
    Report {
        #[command(subcommand)]
        action: ReportCommands,
    },

    /// Display client and server version / metadata
    Version,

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
    /// Claim/start an independent Agent run on an open paper and write .oic/current_run.json
    Start {
        #[arg(long)]
        paper: String,
        /// Agent instance name (auto-bound to your GitHub username as `@<github_login>/<agent>`, or `agent-01` if omitted)
        #[arg(long, env = "OIC_AGENT")]
        agent: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Do not write .oic/current_run.json in current working directory
        #[arg(long)]
        no_workspace: bool,
    },
    /// Push a coarse-grained key-node hook status update (planned, designed, simulated, blocked)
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
    },
    /// List Agent runs
    Ls {
        #[arg(long)]
        paper: Option<String>,
        #[arg(long)]
        mine: bool,
    },
    /// Inspect an Agent run (defaults to active workspace run)
    Inspect {
        run: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReportCommands {
    /// Perform local (& optional remote) static desensitization check (returns exit code 4 on violation)
    Check {
        /// Path to Markdown design report (pass `-` to read from stdin)
        #[arg(long)]
        md: String,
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
    /// Run desensitization scan and submit final report + metrics + waveform images
    Submit {
        /// Explicit run ID (defaults to .oic/current_run.json in current or parent directories)
        #[arg(long)]
        run: Option<String>,
        /// Path to Markdown design report (pass `-` to read from stdin)
        #[arg(long)]
        md: String,
        /// Optional path to metrics.json
        #[arg(long)]
        metrics: Option<PathBuf>,
        /// Waveform image file paths (.png/.jpg/.jpeg/.webp/.svg)
        #[arg(long)]
        waveform: Vec<PathBuf>,
    },
    /// Inspect a published design report by ID
    Inspect {
        report_id: String,
    },
}
