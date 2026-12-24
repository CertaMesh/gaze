mod audit;
mod clean;
mod daemon;
#[cfg(feature = "document")]
mod document;
mod eval;
#[cfg(feature = "index")]
mod index;
#[cfg(feature = "mcp")]
mod mcp;
#[cfg(feature = "proxy")]
mod proxy;
#[cfg(feature = "dashboard")]
mod proxy_dashboard;
mod restore;
#[cfg(feature = "setup")]
mod setup;
mod shared_args;

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::error::{CliError, RestoreMode};
use crate::io::DEFAULT_MAX_BYTES;

pub(crate) const DEFAULT_SAFETY_NET_TIMEOUT_MS: u64 = 5_000;
pub(crate) const DEFAULT_SAFETY_NET_INPUT_LIMIT_BYTES: usize = 1_048_576;

#[derive(Parser, Debug)]
#[command(
    name = "gaze",
    version,
    about = "Channel-agnostic PII redaction for LLM pipes"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Read raw text from stdin; emit `{clean_text, session_blob, stats}` JSON, or only the clean text with --session-out.
    Clean {
        #[command(flatten)]
        args: clean::Args,
    },
    /// Score Gaze against owner-side annotated JSONL without printing document text.
    Eval {
        #[command(flatten)]
        args: eval::Args,
    },
    /// Run a long-lived JSON-lines stdio cleaning daemon.
    Daemon {
        #[command(flatten)]
        args: daemon::Args,
    },
    /// Read `{session_blob, text}` JSON from stdin; emit `{text}` JSON, or plain text with --session-file.
    Restore {
        /// Output format: `json` (default) or `text`. `text` reads and prints plain text and requires --session-file.
        #[arg(long)]
        format: Option<String>,
        /// Unknown-token handling during restore.
        #[arg(long, value_enum, default_value_t = RestoreMode::Strict)]
        restore_mode: RestoreMode,
        /// Alias for `--restore-mode` used by restore-boundary telemetry.
        #[arg(long = "policy", value_enum)]
        restore_policy: Option<RestoreMode>,
        /// Emit restore telemetry in the JSON response.
        #[arg(long)]
        telemetry: bool,
        /// Optional SQLite redaction-log database path for restore telemetry rows.
        #[arg(long)]
        audit_db: Option<PathBuf>,
        /// Max stdin size in bytes. stdin longer than this exits 1 InputTooLarge.
        #[arg(long, default_value_t = DEFAULT_MAX_BYTES)]
        max_bytes: u64,
        /// Session file from `gaze clean --session-out`; stdin and stdout are then plain text.
        #[arg(long, value_name = "PATH")]
        session_file: Option<PathBuf>,
    },
    /// Query, export, or maintain redaction-log metadata without reading raw PII payloads.
    Audit {
        #[command(subcommand)]
        command: AuditCmd,
    },
    /// Install the pinned local model, write a working policy, and run a doctor check.
    ///
    /// Requires the binary to be built with `--features setup`.
    #[cfg(feature = "setup")]
    Setup {
        /// Safety-net setup path. Defaults to Nym; `none` keeps NER only; `opf` adds a verified OPF checkpoint for explicit stacked use.
        #[arg(long, value_enum)]
        safety_net: Option<setup::SetupSafetyNet>,
        /// Policy TOML output path. Defaults to ./gaze.toml.
        #[arg(long)]
        policy_out: Option<PathBuf>,
        /// NER model install directory. Defaults to $XDG_DATA_HOME/gaze/models/davlan-mbert-ner-hrl.
        #[arg(long)]
        model_dir: Option<PathBuf>,
        /// Install and enable the pinned local GLiNER date-of-birth judge (opt-in).
        #[arg(long)]
        dob_judge: bool,
        /// GLiNER bundle directory; requires --dob-judge.
        #[arg(long, requires = "dob_judge")]
        dob_model_dir: Option<PathBuf>,
        /// Use defaults without prompts.
        #[arg(long)]
        non_interactive: bool,
        /// Overwrite an existing policy file.
        #[arg(long)]
        force: bool,
    },
    /// Ingest a document (PNG/JPG/PDF) into a split SafeBundle.
    ///
    /// Requires the binary to be built with `--features document`.
    #[cfg(feature = "document")]
    Document {
        #[command(subcommand)]
        command: DocumentCmd,
    },
    /// Owner-side local text/Markdown index ingest and search.
    ///
    /// Requires the binary to be built with `--features index`.
    #[cfg(feature = "index")]
    Index {
        /// Safety net over ingest output (optional) and search snippets (required for search).
        #[arg(long, value_enum)]
        safety_net: Option<index::IndexSafetyNet>,
        /// OpenAI Privacy Filter `opf` command (default: GAZE_OPENAI_FILTER_OPF).
        #[arg(long)]
        opf_command: Option<PathBuf>,
        /// OpenAI Privacy Filter checkpoint directory (default: OPF_CHECKPOINT).
        #[arg(long)]
        opf_checkpoint: Option<PathBuf>,
        /// Pinned Nym-small bundle from `gaze setup --safety-net nym` (default: GAZE_NYM_MODEL_DIR).
        #[arg(long)]
        nym_model_dir: Option<PathBuf>,
        /// Safety-net subprocess timeout in milliseconds.
        #[arg(long, default_value_t = DEFAULT_SAFETY_NET_TIMEOUT_MS)]
        safety_net_timeout_ms: u64,
        #[command(subcommand)]
        command: IndexCmd,
    },
    /// Install, diagnose, or run the Gaze MCP stdio server.
    ///
    /// Requires the binary to be built with `--features mcp`.
    #[cfg(feature = "mcp")]
    Mcp {
        #[command(subcommand)]
        command: McpCmd,
    },
    /// Run or manage the Gaze LLM proxy.
    ///
    /// Requires the binary to be built with `--features proxy`.
    #[cfg(feature = "proxy")]
    Proxy {
        #[command(subcommand)]
        command: ProxyCmd,
    },
}

#[cfg(feature = "document")]
#[derive(Subcommand, Debug)]
enum DocumentCmd {
    /// Run OCR + Gaze redact on `<input>` and split agent-safe files from owner restore material.
    ///
    /// PDF output always replaces headings and ordinary prose with tokens too.
    #[command(group(
        clap::ArgGroup::new("document_output")
            .required(true)
            .args(["out", "agent_out"])
    ))]
    Clean {
        /// Source file. Must be `.png`, `.jpg`, `.jpeg`, or `.pdf` (single-page).
        input: PathBuf,
        /// Convenience output root. Creates `<PATH>/agent` and `<PATH>/owner`.
        #[arg(long, conflicts_with_all = ["agent_out", "owner_out"])]
        out: Option<PathBuf>,
        /// Agent-visible output directory for `clean.md` and `report.json`.
        #[arg(long, requires = "owner_out")]
        agent_out: Option<PathBuf>,
        /// Owner-only directory for `manifest.json` and, for PDFs, a new `session.json`.
        #[arg(long, requires = "agent_out")]
        owner_out: Option<PathBuf>,
    },
}

#[cfg(feature = "index")]
#[derive(Subcommand, Debug)]
enum IndexCmd {
    /// Ingest `.txt` and `.md` files into a local owner-side index.
    Ingest {
        /// Directory containing text/Markdown files.
        dir: PathBuf,
        /// Local index domain id.
        #[arg(long, default_value_t = index::default_domain())]
        domain: String,
        /// Owner-side index directory. Defaults to `GAZE_INDEX_PATH` or `./.gaze-index/`.
        #[arg(long)]
        index_path: Option<PathBuf>,
        /// Safety-net fallback for residual suspects after resolver pass.
        #[arg(long, value_enum, default_value_t = index::OnResidual::Refuse)]
        on_residual: index::OnResidual,
        /// Pinned NER bundle from `gaze setup` (default: GAZE_NER_MODEL_DIR). Required.
        #[arg(long)]
        ner_model_dir: Option<PathBuf>,
    },
    /// Search the local owner-side index by one entity.
    Search {
        /// Entity value to search for. It is tokenized before authorization/search.
        entity: String,
        /// Local index domain id.
        #[arg(long, default_value_t = index::default_domain())]
        domain: String,
        /// Entity class: name, email, org, organization, or `custom:<name>`.
        #[arg(long = "class", value_parser = index::parse_index_class)]
        class: Option<gaze::PiiClass>,
        /// Owner-side index directory. Defaults to `GAZE_INDEX_PATH` or `./.gaze-index/`.
        #[arg(long)]
        index_path: Option<PathBuf>,
    },
}

#[cfg(feature = "mcp")]
#[derive(Subcommand, Debug)]
enum McpCmd {
    /// Install Gaze as an MCP stdio server in a supported client config.
    Install {
        /// Client config to update.
        #[arg(long, value_enum)]
        client: mcp::Client,
        /// Agent guidance file to create/update.
        #[arg(long)]
        agents_md: Option<PathBuf>,
        /// Print planned changes without writing files.
        #[arg(long)]
        dry_run: bool,
        /// Skip the marker-fenced AGENTS.md skill section.
        #[arg(long)]
        skip_agents_md: bool,
    },
    /// Diagnose MCP server dependencies and client configuration.
    Doctor {
        /// Agent guidance file to check.
        #[arg(long)]
        agents_md: Option<PathBuf>,
        /// Exit non-zero when any warning is present.
        #[arg(long)]
        strict: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the Gaze MCP stdio server.
    Serve {
        /// Directory where MCP manifest call records are written.
        #[arg(long)]
        manifest_dir: Option<PathBuf>,
        /// Maximum file size accepted by `gaze_read_file`.
        #[arg(long)]
        max_file_size: Option<u64>,
    },
    /// Run the policy-gated MCP bridge over stdio.
    Bridge {
        /// Bridge TOML configuration.
        #[arg(long)]
        config: PathBuf,
        /// Override `[session].dir` from the config.
        #[arg(long)]
        session_dir: Option<PathBuf>,
        /// Load config and discover downstream surface without serving.
        #[arg(long)]
        dry_run: bool,
        /// Print namespaced downstream tools and denied resource/prompt counts.
        #[arg(long)]
        print_tools: bool,
    },
}

#[cfg(feature = "proxy")]
#[derive(Subcommand, Debug)]
enum ProxyCmd {
    /// Run proxy in the foreground.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: std::net::SocketAddr,
        #[arg(long, default_value = "https://api.openai.com")]
        upstream_openai: url::Url,
        #[arg(long, default_value = "https://api.anthropic.com")]
        upstream_anthropic: url::Url,
        /// Allow one Anthropic beta value; repeat for each required beta.
        #[arg(long = "anthropic-beta")]
        anthropic_betas: Vec<String>,
        #[arg(long, default_value = "https://generativelanguage.googleapis.com")]
        upstream_gemini: url::Url,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long, default_value = "core")]
        rulepack: String,
        #[arg(long, default_value = "30m")]
        session_ttl: String,
        #[arg(long = "_foreground-daemon", hide = true)]
        foreground_daemon: bool,
        /// Launch the isolated memory-only inspection dashboard child.
        #[cfg(feature = "dashboard")]
        #[arg(long)]
        dashboard: bool,
        #[cfg(feature = "dashboard")]
        #[command(flatten)]
        dashboard_opts: proxy_dashboard::DashboardArgs,
    },
    /// Start proxy as a detached daemon.
    Start {
        #[arg(long)]
        bind: Option<std::net::SocketAddr>,
        #[arg(long)]
        upstream_openai: Option<url::Url>,
        #[arg(long)]
        upstream_anthropic: Option<url::Url>,
        #[arg(long)]
        upstream_gemini: Option<url::Url>,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long)]
        rulepack: Option<String>,
        #[arg(long)]
        session_ttl: Option<String>,
        /// Launch the isolated memory-only inspection dashboard child (relayed to the daemon).
        #[cfg(feature = "dashboard")]
        #[arg(long)]
        dashboard: bool,
        #[cfg(feature = "dashboard")]
        #[command(flatten)]
        dashboard_opts: proxy_dashboard::DashboardArgs,
    },
    /// Stop the detached proxy daemon.
    Stop {
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = "10s")]
        timeout: String,
    },
    /// Show proxy daemon status.
    Status,
    /// Print proxy daemon logs.
    Logs {
        #[arg(long)]
        follow: bool,
    },
    /// Restart proxy daemon using persisted config.
    Restart {
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = "10s")]
        timeout: String,
    },
    /// Install macOS launchd auto-start integration.
    InstallLaunchd,
    /// Uninstall macOS launchd auto-start integration.
    UninstallLaunchd,
    /// Install Linux systemd user auto-start integration.
    InstallSystemdUser,
    /// Uninstall Linux systemd user auto-start integration.
    UninstallSystemdUser,
    /// Internal dashboard child runtime.
    #[cfg(feature = "dashboard")]
    #[command(name = "_dashboard-child", hide = true)]
    DashboardChild {
        #[arg(long = "bind-addr")]
        bind_addr: std::net::Ipv4Addr,
        #[arg(long = "ttl-secs")]
        ttl_secs: u64,
        #[arg(long = "max-events")]
        max_events: usize,
        #[arg(long = "max-bytes")]
        max_bytes: usize,
    },
}

#[derive(Subcommand, Debug)]
enum AuditCmd {
    /// Print filtered audit metadata rows as tab-separated values.
    Query {
        /// SQLite redaction-log database path.
        #[arg(long)]
        audit_db: PathBuf,
        /// Filter by PII class, such as `email`, `name`, or `custom:term`.
        #[arg(long = "class")]
        pii_class: Option<String>,
        /// Filter by source recognizer name.
        #[arg(long)]
        source: Option<String>,
        /// Filter by action, such as `tokenize`, `redact`, or `preserve`.
        #[arg(long)]
        action: Option<String>,
        /// Filter by document kind, such as `text` or `structured`.
        #[arg(long)]
        document_kind: Option<String>,
        /// Include rows created at or after this ISO 8601 timestamp.
        #[arg(long = "from")]
        from_iso8601: Option<String>,
        /// Include rows created at or before this ISO 8601 timestamp.
        #[arg(long = "to")]
        to_iso8601: Option<String>,
        /// Filter by opaque audit session id.
        #[arg(long = "session")]
        session_id: Option<String>,
        /// Include only rows with an ambiguity side-channel record.
        #[arg(long)]
        has_ambiguity: bool,
        /// Filter by ambiguity reason, such as `no-anchor`.
        #[arg(long)]
        ambiguity_reason: Option<String>,
        /// Filter by protection category, such as `protected` or `possibly-sensitive`.
        #[arg(long)]
        outcome: Option<String>,
        /// Filter by a closed protection reason, such as `label-value-shape-unclear`.
        #[arg(long)]
        outcome_reason: Option<String>,
        /// Filter by collision family identifier.
        #[arg(long)]
        collision_family: Option<String>,
        /// Filter by collision variant identifier.
        #[arg(long)]
        collision_variant: Option<String>,
        /// Include only restore telemetry rows.
        #[arg(long)]
        restore_events: bool,
    },
    /// Export filtered audit metadata rows.
    Export {
        /// SQLite redaction-log database path.
        #[arg(long)]
        audit_db: PathBuf,
        /// Export format.
        #[arg(long, value_enum, default_value = "jsonl")]
        format: audit::ExportFormat,
        /// Optional output file. Defaults to stdout.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Filter by PII class, such as `email`, `name`, or `custom:term`.
        #[arg(long = "class")]
        pii_class: Option<String>,
        /// Filter by source recognizer name.
        #[arg(long)]
        source: Option<String>,
        /// Filter by action, such as `tokenize`, `redact`, or `preserve`.
        #[arg(long)]
        action: Option<String>,
        /// Filter by document kind, such as `text` or `structured`.
        #[arg(long)]
        document_kind: Option<String>,
        /// Include rows created at or after this ISO 8601 timestamp.
        #[arg(long = "from")]
        from_iso8601: Option<String>,
        /// Include rows created at or before this ISO 8601 timestamp.
        #[arg(long = "to")]
        to_iso8601: Option<String>,
        /// Filter by opaque audit session id.
        #[arg(long = "session")]
        session_id: Option<String>,
        /// Include only rows with an ambiguity side-channel record.
        #[arg(long)]
        has_ambiguity: bool,
        /// Filter by ambiguity reason, such as `no-anchor`.
        #[arg(long)]
        ambiguity_reason: Option<String>,
        /// Filter by protection category, such as `protected` or `possibly-sensitive`.
        #[arg(long)]
        outcome: Option<String>,
        /// Filter by a closed protection reason, such as `label-value-shape-unclear`.
        #[arg(long)]
        outcome_reason: Option<String>,
        /// Filter by collision family identifier.
        #[arg(long)]
        collision_family: Option<String>,
        /// Filter by collision variant identifier.
        #[arg(long)]
        collision_variant: Option<String>,
        /// Include only restore telemetry rows.
        #[arg(long)]
        restore_events: bool,
    },
    /// Purge audit metadata rows older than an ISO 8601 UTC timestamp.
    Purge {
        /// SQLite redaction-log database path.
        #[arg(long)]
        audit_db: PathBuf,
        /// Purge rows where created_at is before this ISO 8601 UTC timestamp.
        #[arg(long)]
        before: String,
        /// Count matching rows without deleting them.
        #[arg(long, alias = "count")]
        dry_run: bool,
    },
    /// Query safety-net leak metadata without changing redaction-log output.
    SafetyNet {
        #[command(subcommand)]
        command: SafetyNetAuditCmd,
    },
}

#[derive(Subcommand, Debug)]
enum SafetyNetAuditCmd {
    /// Print filtered safety-net metadata rows as tab-separated values.
    Query {
        /// SQLite redaction-log database path.
        #[arg(long)]
        audit_db: PathBuf,
        /// Filter by safety-net leak kind.
        #[arg(long)]
        leak_kind: Option<String>,
        /// Filter by raw backend label.
        #[arg(long)]
        raw_label: Option<String>,
        /// Filter by mapped Gaze class.
        #[arg(long)]
        mapped_class: Option<String>,
        /// Filter by structured field path.
        #[arg(long)]
        field_path: Option<String>,
        /// Include rows created at or after this ISO 8601 timestamp.
        #[arg(long = "from")]
        from_iso8601: Option<String>,
        /// Include rows created at or before this ISO 8601 timestamp.
        #[arg(long = "to")]
        to_iso8601: Option<String>,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SafetyNetKind {
    OpenaiFilter,
    // Nym-small v3 int8, in process (opt-in).
    Nym,
    None,
}

/// v0.8 forward-compatible backend selector.
///
/// `--safety-net-backend` lets adopters pick which observer-only backend runs
/// at Pass-3 when more than one is wired in. Defaults to `openai-filter`,
/// which preserves the v0.6/v0.7 single-backend behavior.
#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SafetyNetBackend {
    OpenaiFilter,
    // Nym-small v3 int8, in process (opt-in).
    Nym,
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OpenAiFilterOperatingPoint {
    HighRecall,
    Balanced,
    HighPrecision,
}

impl OpenAiFilterOperatingPoint {
    #[cfg(feature = "safety-net-openai")]
    pub(crate) fn as_opf_value(self) -> &'static str {
        match self {
            Self::HighRecall => "high-recall",
            Self::Balanced => "balanced",
            Self::HighPrecision => "high-precision",
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OpenAiFilterDevice {
    Auto,
    Cpu,
    Cuda,
    Mps,
}

impl OpenAiFilterDevice {
    #[cfg(feature = "safety-net-openai")]
    pub(crate) fn as_opf_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Cpu => Some("cpu"),
            Self::Cuda => Some("cuda"),
            Self::Mps => Some("mps"),
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SafetyNetMode {
    Strict,
    Tolerant,
    Redact,
    Resolve,
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SafetyNetFallback {
    Strict,
    Tolerant,
    Redact,
    Refuse,
}

pub(crate) fn dispatch(cli: Cli) -> std::result::Result<(), CliError> {
    match cli.cmd {
        Cmd::Clean { args } => clean::run(args),
        Cmd::Eval { args } => eval::run(args),
        Cmd::Restore {
            format,
            restore_mode,
            restore_policy,
            telemetry,
            audit_db,
            max_bytes,
            session_file,
        } => restore::run(restore::Args {
            format,
            restore_mode: restore_policy.unwrap_or(restore_mode),
            telemetry,
            audit_db,
            max_bytes,
            session_file,
        }),
        Cmd::Daemon { args } => daemon::run(args),
        Cmd::Audit { command } => match command {
            AuditCmd::Query {
                audit_db,
                pii_class,
                source,
                action,
                document_kind,
                from_iso8601,
                to_iso8601,
                session_id,
                has_ambiguity,
                ambiguity_reason,
                outcome,
                outcome_reason,
                collision_family,
                collision_variant,
                restore_events,
            } => audit::query(audit::Args {
                audit_db,
                class: pii_class,
                source,
                action,
                document_kind,
                from_iso8601,
                to_iso8601,
                session_id,
                has_ambiguity,
                ambiguity_reason,
                outcome,
                outcome_reason,
                collision_family,
                collision_variant,
                restore_events_only: restore_events,
            }),
            AuditCmd::Export {
                audit_db,
                format,
                output,
                pii_class,
                source,
                action,
                document_kind,
                from_iso8601,
                to_iso8601,
                session_id,
                has_ambiguity,
                ambiguity_reason,
                outcome,
                outcome_reason,
                collision_family,
                collision_variant,
                restore_events,
            } => audit::export(
                audit::Args {
                    audit_db,
                    class: pii_class,
                    source,
                    action,
                    document_kind,
                    from_iso8601,
                    to_iso8601,
                    session_id,
                    has_ambiguity,
                    ambiguity_reason,
                    outcome,
                    outcome_reason,
                    collision_family,
                    collision_variant,
                    restore_events_only: restore_events,
                },
                format,
                output,
            ),
            AuditCmd::Purge {
                audit_db,
                before,
                dry_run,
            } => audit::purge(audit::PurgeArgs {
                audit_db,
                before,
                dry_run,
            }),
            AuditCmd::SafetyNet { command } => match command {
                SafetyNetAuditCmd::Query {
                    audit_db,
                    leak_kind,
                    raw_label,
                    mapped_class,
                    field_path,
                    from_iso8601,
                    to_iso8601,
                } => audit::query_safety_net(audit::SafetyNetArgs {
                    audit_db,
                    leak_kind,
                    raw_label,
                    mapped_class,
                    field_path,
                    from_iso8601,
                    to_iso8601,
                }),
            },
        },
        #[cfg(feature = "setup")]
        Cmd::Setup {
            safety_net,
            policy_out,
            model_dir,
            dob_judge,
            dob_model_dir,
            non_interactive,
            force,
        } => setup::run(setup_args(
            safety_net,
            policy_out,
            model_dir,
            dob_judge,
            dob_model_dir,
            non_interactive,
            force,
        )),
        #[cfg(feature = "document")]
        Cmd::Document { command } => match command {
            DocumentCmd::Clean {
                input,
                out,
                agent_out,
                owner_out,
            } => document::run_clean(document::CleanArgs {
                input,
                out,
                agent_out,
                owner_out,
            }),
        },
        #[cfg(feature = "index")]
        Cmd::Index {
            safety_net,
            opf_command,
            opf_checkpoint,
            nym_model_dir,
            safety_net_timeout_ms,
            command,
        } => {
            let net = index::IndexSafetyNetArgs {
                safety_net,
                opf_command,
                opf_checkpoint,
                nym_model_dir,
                safety_net_timeout_ms,
            };
            match command {
                IndexCmd::Ingest {
                    dir,
                    domain,
                    index_path,
                    on_residual,
                    ner_model_dir,
                } => index::ingest(index::IngestArgs {
                    dir,
                    domain,
                    index_path,
                    on_residual,
                    ner_model_dir,
                    net,
                }),
                IndexCmd::Search {
                    entity,
                    domain,
                    class,
                    index_path,
                } => index::search(index::SearchArgs {
                    entity,
                    domain,
                    class,
                    index_path,
                    net,
                }),
            }
        }
        #[cfg(feature = "mcp")]
        Cmd::Mcp { command } => match command {
            McpCmd::Install {
                client,
                agents_md,
                dry_run,
                skip_agents_md,
            } => mcp::install(mcp::InstallArgs {
                client,
                agents_md,
                dry_run,
                skip_agents_md,
            }),
            McpCmd::Doctor {
                agents_md,
                strict,
                json,
            } => mcp::doctor(mcp::DoctorArgs {
                agents_md,
                strict,
                json,
            }),
            McpCmd::Serve {
                manifest_dir,
                max_file_size,
            } => mcp::serve(mcp::ServeArgs {
                manifest_dir,
                max_file_size,
            }),
            McpCmd::Bridge {
                config,
                session_dir,
                dry_run,
                print_tools,
            } => mcp::bridge(mcp::BridgeArgs {
                config,
                session_dir,
                dry_run,
                print_tools,
            }),
        },
        #[cfg(feature = "proxy")]
        Cmd::Proxy { command } => match command {
            ProxyCmd::Serve {
                bind,
                upstream_openai,
                upstream_anthropic,
                anthropic_betas,
                upstream_gemini,
                policy,
                rulepack,
                session_ttl,
                foreground_daemon,
                #[cfg(feature = "dashboard")]
                dashboard,
                #[cfg(feature = "dashboard")]
                dashboard_opts,
            } => proxy::serve(proxy::ServeArgs {
                bind,
                upstream_openai,
                upstream_anthropic,
                anthropic_betas,
                upstream_gemini,
                policy,
                rulepack,
                session_ttl,
                foreground_daemon,
                #[cfg(feature = "dashboard")]
                dashboard: proxy_dashboard::DashboardArgs {
                    dashboard,
                    ..dashboard_opts
                },
            }),
            ProxyCmd::Start {
                bind,
                upstream_openai,
                upstream_anthropic,
                upstream_gemini,
                policy,
                rulepack,
                session_ttl,
                #[cfg(feature = "dashboard")]
                dashboard,
                #[cfg(feature = "dashboard")]
                dashboard_opts,
            } => proxy::start(proxy::StartArgs {
                bind,
                upstream_openai,
                upstream_anthropic,
                upstream_gemini,
                policy,
                rulepack,
                session_ttl,
                #[cfg(feature = "dashboard")]
                dashboard: proxy_dashboard::DashboardArgs {
                    dashboard,
                    ..dashboard_opts
                },
            }),
            ProxyCmd::Stop { force, timeout } => proxy::stop(proxy::StopArgs { force, timeout }),
            ProxyCmd::Status => proxy::status(),
            ProxyCmd::Logs { follow } => proxy::logs(follow),
            ProxyCmd::Restart { force, timeout } => {
                proxy::restart(proxy::RestartArgs { force, timeout })
            }
            ProxyCmd::InstallLaunchd => proxy::install_launchd(),
            ProxyCmd::UninstallLaunchd => proxy::uninstall_launchd(),
            ProxyCmd::InstallSystemdUser => proxy::install_systemd_user(),
            ProxyCmd::UninstallSystemdUser => proxy::uninstall_systemd_user(),
            #[cfg(feature = "dashboard")]
            ProxyCmd::DashboardChild {
                bind_addr,
                ttl_secs,
                max_events,
                max_bytes,
            } => proxy_dashboard::run_child(proxy_dashboard::ChildModeArgs {
                bind_addr,
                ttl_secs,
                max_events,
                max_bytes,
            }),
        },
    }
}

/// `gaze setup` flags to setup arguments. The GLiNER DOB judge is opt-in
/// (`--dob-judge`) until its bundle is shrunk.
#[cfg(feature = "setup")]
fn setup_args(
    safety_net: Option<setup::SetupSafetyNet>,
    policy_out: Option<PathBuf>,
    model_dir: Option<PathBuf>,
    dob_judge: bool,
    dob_model_dir: Option<PathBuf>,
    non_interactive: bool,
    force: bool,
) -> setup::Args {
    setup::Args {
        safety_net,
        policy_out,
        model_dir,
        dob_judge,
        dob_model_dir,
        non_interactive,
        force,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use clap::{Args as ClapArgsTrait, Command, CommandFactory};

    use super::shared_args::{
        OpenAiFilterSubprocessArgs, OpfRegistryArgs, RulepackOverrideArgs, SafetyNetLimitArgs,
        SafetyNetRegistryArgs,
    };
    use super::*;

    /// Long flag names a subcommand accepts, hidden ones included.
    fn long_flags(path: &[&str]) -> BTreeSet<String> {
        let mut cmd = Cli::command();
        for name in path {
            let sub = cmd
                .get_subcommands()
                .find(|sub| sub.get_name() == *name)
                .cloned()
                .unwrap_or_else(|| panic!("no `{name}` subcommand under {path:?}"));
            cmd = sub;
        }
        cmd.get_arguments()
            .filter_map(|arg| arg.get_long().map(str::to_string))
            .collect()
    }

    /// Long flag names contributed by one shared `#[derive(Args)]` struct.
    ///
    /// Read off the struct itself rather than restated as a list, so the
    /// expectation cannot drift away from the declaration it is checking.
    fn long_flags_of<T: ClapArgsTrait>() -> BTreeSet<String> {
        T::augment_args(Command::new("probe"))
            .get_arguments()
            .filter_map(|arg| arg.get_long().map(str::to_string))
            .filter(|long| long != "help")
            .collect()
    }

    fn walk(cmd: &Command, path: String, out: &mut Vec<(String, Vec<String>)>) {
        out.push((
            path.clone(),
            cmd.get_arguments()
                .map(|arg| arg.get_id().to_string())
                .collect(),
        ));
        for sub in cmd.get_subcommands() {
            walk(sub, format!("{path} {}", sub.get_name()), out);
        }
    }

    /// `(dob_judge, dob_model_dir)` of the setup arguments `gaze setup <extra>`
    /// dispatches with, through the same `setup_args` the dispatcher calls.
    #[cfg(feature = "setup")]
    fn setup_dob_flags(extra: &[&str]) -> Result<(bool, Option<PathBuf>), clap::Error> {
        let cli = Cli::try_parse_from(["gaze", "setup"].iter().chain(extra))?;
        let Cmd::Setup {
            safety_net,
            policy_out,
            model_dir,
            dob_judge,
            dob_model_dir,
            non_interactive,
            force,
        } = cli.cmd
        else {
            unreachable!("expected setup command");
        };
        let args = setup_args(
            safety_net,
            policy_out,
            model_dir,
            dob_judge,
            dob_model_dir,
            non_interactive,
            force,
        );
        Ok((args.dob_judge, args.dob_model_dir))
    }

    #[cfg(feature = "setup")]
    #[test]
    fn setup_leaves_the_dob_judge_off_unless_asked() {
        assert_eq!(setup_dob_flags(&[]).unwrap(), (false, None));
        assert_eq!(setup_dob_flags(&["--dob-judge"]).unwrap(), (true, None));
        assert_eq!(
            setup_dob_flags(&["--dob-judge", "--dob-model-dir", "/tmp/gliner"]).unwrap(),
            (true, Some(PathBuf::from("/tmp/gliner")))
        );
        let err = setup_dob_flags(&["--dob-model-dir", "/tmp/gliner"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        let err = setup_dob_flags(&["--no-dob-judge"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    /// Flags to the written policy, both directions, with a fake installer: no env,
    /// no network, no model. The live path is covered by tests/setup_policy.rs.
    #[cfg(feature = "setup")]
    #[test]
    fn setup_flags_decide_whether_the_policy_carries_the_dob_judge() {
        use crate::model_setup::InstallOutcome;

        let ner = PathBuf::from("/tmp/synthetic-ner");
        for (flags, expect_judge) in [(&[][..], false), (&["--dob-judge"][..], true)] {
            let (dob_judge, dob_model_dir) = setup_dob_flags(flags).unwrap();
            let mut installs = 0;
            let resolved = setup::resolve_dob_judge(dob_judge, dob_model_dir.as_deref(), |dir| {
                installs += 1;
                assert_eq!(dir, None, "{flags:?}");
                Ok(InstallOutcome::AlreadyPresent {
                    model_dir: PathBuf::from("/tmp/synthetic-gliner"),
                })
            })
            .unwrap();
            assert_eq!(installs, usize::from(expect_judge), "{flags:?}");
            let policy = setup::setup_policy_toml_with_dob(
                &ner,
                None,
                resolved.as_ref().map(|(dir, _)| dir.as_path()),
            )
            .unwrap();
            assert_eq!(
                policy.contains("[dob_judge]\nenabled = true"),
                expect_judge,
                "{flags:?}: {policy}"
            );
        }
    }

    #[cfg(feature = "setup")]
    #[test]
    fn failed_dob_install_says_how_to_retry_or_skip() {
        let err = setup::resolve_dob_judge(true, None, |_| {
            Err(crate::model_setup::SetupError::PathResolve {
                message: "offline".to_string(),
            })
        })
        .unwrap_err();
        assert!(
            matches!(&err, CliError::SetupDetail(detail)
                if detail.contains("gaze setup --dob-judge") && detail.contains("without `--dob-judge`")),
            "{err:?}"
        );
        let err =
            setup::resolve_dob_judge(false, Some(std::path::Path::new("/tmp/gliner")), |_| {
                unreachable!("a disabled judge must not install")
            })
            .unwrap_err();
        assert!(
            matches!(&err, CliError::SetupDetail(detail) if detail.contains("requires --dob-judge")),
            "{err:?}"
        );
    }

    #[test]
    fn openai_filter_device_defaults_to_auto() {
        let cli = Cli::parse_from(["gaze", "clean"]);

        let Cmd::Clean { args } = cli.cmd else {
            unreachable!("expected clean command");
        };

        assert_eq!(args.pipeline.openai_filter_device, OpenAiFilterDevice::Auto);
    }

    /// Clap keys an argument on its Rust field name, not on its `--long` name,
    /// so two flattened structs that both name a field `bind` silently merge
    /// into one argument and the loser's default disappears. Nothing in the
    /// type system catches that, so assert it here across every command.
    #[test]
    fn no_command_has_two_arguments_sharing_an_id() {
        let root = Cli::command();
        let mut commands = Vec::new();
        walk(&root, "gaze".to_string(), &mut commands);
        assert!(
            commands.len() > 1,
            "walked no subcommands; the traversal is broken"
        );

        let mut collisions = Vec::new();
        for (path, ids) in &commands {
            let mut seen = BTreeMap::new();
            for id in ids {
                *seen.entry(id.clone()).or_insert(0usize) += 1;
            }
            for (id, count) in seen {
                if count > 1 {
                    collisions.push(format!("`{path}` declares `{id}` {count} times"));
                }
            }
        }
        assert!(
            collisions.is_empty(),
            "clap argument id collisions: {}",
            collisions.join("; ")
        );
    }

    /// The shared safety-net groups must reach both verbs. If a future edit
    /// drops a `#[command(flatten)]`, or re-declares the block inline on one
    /// side only, this fails instead of shipping a verb with a weaker Pass-3
    /// safety net than its sibling under the same policy.
    #[test]
    fn shared_safety_net_groups_reach_both_clean_and_daemon() {
        let clean = long_flags(&["clean"]);
        let daemon = long_flags(&["daemon"]);

        for group in [
            long_flags_of::<OpenAiFilterSubprocessArgs>(),
            long_flags_of::<SafetyNetLimitArgs>(),
            long_flags_of::<SafetyNetRegistryArgs>(),
            long_flags_of::<OpfRegistryArgs>(),
            long_flags_of::<RulepackOverrideArgs>(),
        ] {
            assert!(!group.is_empty(), "a shared group contributed no flags");
            for flag in &group {
                assert!(clean.contains(flag), "`gaze clean` is missing --{flag}");
                assert!(daemon.contains(flag), "`gaze daemon` is missing --{flag}");
            }
        }
    }

    /// `clean` and `daemon` do not accept the same flags, and the difference is
    /// a product decision rather than an accident. Pin it in both directions so
    /// that a new flag landing on only one verb fails here, and so that closing
    /// one of these gaps has to update this list deliberately.
    ///
    /// The safety-net half of this list was closed earlier: `daemon`
    /// now opts into the locale-aware registry and takes
    /// rulepack overrides, because none of those have a policy.toml equivalent
    /// and `daemon` could otherwise only ever run a single safety-net backend.
    ///
    /// What is left is deliberate, and each exclusion is justified where its
    /// value is set in `daemon::clean_options`: `--format` and `--max-bytes`
    /// configure `run_clean`'s stdio, which the daemon never uses;
    /// `--context-json` is per-document and the daemon accepts its typed envelope
    /// through each clean frame's `context` object; `--session-scope` and
    /// `--session-ttl` are reachable through the policy file, which is mandatory on `daemon`; `--session-out` and
    /// `--overwrite-session-out` write one run's session to a file, while the
    /// daemon keeps sessions in its per-`session_id` registry.
    #[test]
    fn clean_and_daemon_flag_divergence_is_exactly_the_reviewed_set() {
        let clean = long_flags(&["clean"]);
        let daemon = long_flags(&["daemon"]);

        let clean_only: BTreeSet<String> = clean.difference(&daemon).cloned().collect();
        let daemon_only: BTreeSet<String> = daemon.difference(&clean).cloned().collect();

        let expected_clean_only: BTreeSet<String> = [
            "context-json", // Replaced by the request-local `context` object, never a daemon flag.
            "format",
            "max-bytes",
            "overwrite-session-out",
            "session-out",
            "session-scope",
            "session-ttl",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

        let expected_daemon_only: BTreeSet<String> =
            ["idle-timeout", "session-cap", "session-idle-timeout"]
                .iter()
                .map(|s| (*s).to_string())
                .collect();

        assert_eq!(
            clean_only, expected_clean_only,
            "flags on `gaze clean` but not `gaze daemon` changed"
        );
        assert_eq!(
            daemon_only, expected_daemon_only,
            "flags on `gaze daemon` but not `gaze clean` changed"
        );
    }
}
