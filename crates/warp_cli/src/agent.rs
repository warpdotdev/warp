use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use clap::builder::PossibleValue;
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::SortOrderArg;
use crate::config_file::ConfigFileArgs;
use crate::environment::EnvironmentCreateArgs;
use crate::json_filter::JsonOutput;
use crate::mcp::MCPSpec;
use crate::model::ModelArgs;
use crate::scope::{ObjectScope, TeamSelection};
use crate::share::ShareArgs;
use crate::skill::SkillSpec;

/// Output format for agent results.
#[derive(Debug, Copy, Clone, ValueEnum, Eq, PartialEq, Default)]
pub enum OutputFormat {
    /// Output as JSON.
    #[value(name = "json")]
    Json,
    /// Output as newline-delimited JSON.
    #[value(name = "ndjson")]
    Ndjson,
    /// Output as human-readable text.
    #[default]
    #[value(name = "pretty")]
    Pretty,
    /// Output as plain text.
    #[value(name = "text")]
    Text,
}

/// Validates a canonical bare HTTPS authority supplied by repository execution configuration.
pub fn validate_git_host(host: &str) -> Result<(), &'static str> {
    let url = url::Url::parse(&format!("https://{host}")).map_err(|_| "invalid git host")?;
    if host.is_empty()
        || !host.is_ascii()
        || host.chars().any(|c| c.is_whitespace() || c.is_control())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
        || url.host_str().is_none()
        || url[url::Position::BeforeHost..url::Position::AfterPort] != *host
    {
        return Err("git host must be a canonical bare HTTPS authority");
    }
    Ok(())
}

pub fn validate_repository_host(
    forge: RepositoryForge,
    host: Option<&str>,
    instance: Option<&str>,
) -> Result<(), &'static str> {
    let Some(host) = host else {
        return if instance.is_none() {
            Ok(())
        } else {
            Err("code forge instance requires an explicit host")
        };
    };
    validate_git_host(host)?;
    let (default, supports_instances) = match forge {
        RepositoryForge::GitHub => ("github.com", true),
        RepositoryForge::GitLab => ("gitlab.com", false),
        RepositoryForge::AzureDevOps => ("dev.azure.com", false),
    };
    if let Some(instance) = instance {
        if !supports_instances
            || instance.is_empty()
            || !instance
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("invalid or unsupported code forge instance");
        }
        if matches!(host, "github.com" | "gitlab.com" | "dev.azure.com") {
            return Err("code forge instance requires a non-default host");
        }
    } else if host != default {
        return Err("non-default forge host requires a code forge instance");
    }
    Ok(())
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.to_possible_value().expect("no values are skipped");
        f.write_str(value.get_name())
    }
}

/// Source-control provider for a repository checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RepositoryForge {
    #[serde(rename = "GITHUB")]
    GitHub,
    #[serde(rename = "GITLAB")]
    GitLab,
    #[serde(rename = "AZURE_DEVOPS")]
    AzureDevOps,
}
/// Server-supplied repository HEAD used to prepare an agent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RepositoryHeadRef {
    CommitSha(String),
    Branch(String),
}

impl RepositoryHeadRef {
    pub fn value(&self) -> &str {
        match self {
            Self::CommitSha(value) | Self::Branch(value) => value,
        }
    }
}

/// Canonical repository identity used by server-owned preparation instructions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryIdentity {
    pub code_forge: RepositoryForge,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_forge_instance_uid: Option<String>,
    #[serde(rename = "owner")]
    pub repo_owner: String,
    #[serde(rename = "repo")]
    pub repo_name: String,
}

impl RepositoryIdentity {
    pub fn host(&self) -> &str {
        self.git_host.as_deref().unwrap_or(match self.code_forge {
            RepositoryForge::GitHub => "github.com",
            RepositoryForge::GitLab => "gitlab.com",
            RepositoryForge::AzureDevOps => "dev.azure.com",
        })
    }

    pub fn identity(&self) -> (RepositoryForge, String, Option<String>, String, String) {
        (
            self.code_forge,
            self.host().to_owned(),
            self.code_forge_instance_uid.clone(),
            self.repo_owner.to_lowercase(),
            self.repo_name.to_lowercase(),
        )
    }

    fn validate(&self) -> Result<(), String> {
        validate_repository_host(
            self.code_forge,
            self.git_host.as_deref(),
            self.code_forge_instance_uid.as_deref(),
        )
        .map_err(str::to_owned)?;
        if self.repo_owner.is_empty() || self.repo_owner.trim() != self.repo_owner {
            return Err(
                "repo_owner must not be empty or contain surrounding whitespace".to_string(),
            );
        }
        if self.repo_name.is_empty() || self.repo_name.trim() != self.repo_name {
            return Err(
                "repo_name must not be empty or contain surrounding whitespace".to_string(),
            );
        }
        Ok(())
    }
}

/// Server-supplied repository preparation override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryPreparationOverride {
    pub code_forge: RepositoryForge,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_forge_instance_uid: Option<String>,
    pub repo_owner: String,
    pub repo_name: String,
    pub head: RepositoryHeadRef,
    pub clone_from: Option<RepositoryIdentity>,
    #[serde(default)]
    pub preserve_origin: bool,
}

impl RepositoryPreparationOverride {
    pub fn identity(&self) -> (RepositoryForge, String, Option<String>, String, String) {
        self.repository_identity().identity()
    }

    fn repository_identity(&self) -> RepositoryIdentity {
        RepositoryIdentity {
            code_forge: self.code_forge,
            git_host: self.git_host.clone(),
            code_forge_instance_uid: self.code_forge_instance_uid.clone(),
            repo_owner: self.repo_owner.clone(),
            repo_name: self.repo_name.clone(),
        }
    }

    fn validate(&self) -> Result<(), String> {
        self.repository_identity().validate()?;
        if let Some(clone_from) = &self.clone_from {
            clone_from.validate()?;
        }
        match &self.head {
            RepositoryHeadRef::CommitSha(commit_sha) => {
                if commit_sha.len() != 40
                    || !commit_sha
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
                {
                    return Err(
                        "commit SHA must be an exact 40-character lowercase hexadecimal SHA"
                            .to_string(),
                    );
                }
            }
            RepositoryHeadRef::Branch(branch) => {
                if branch.is_empty() || branch.trim() != branch {
                    return Err(
                        "branch must not be empty or contain surrounding whitespace".to_string()
                    );
                }
            }
        }
        if self.clone_from.is_some() && !self.preserve_origin {
            return Err("clone_from requires preserve_origin".to_string());
        }
        if self.preserve_origin && self.clone_from.is_none() {
            return Err("preserve_origin requires clone_from".to_string());
        }
        Ok(())
    }
}

impl FromStr for RepositoryPreparationOverride {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let preparation_override = serde_json::from_str::<Self>(value)
            .map_err(|error| format!("invalid repository preparation override JSON: {error}"))?;
        preparation_override.validate()?;
        Ok(preparation_override)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    PlainText(String),
    SavedPrompt(String),
}

impl fmt::Display for Prompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Prompt::PlainText(text) => write!(f, "Prompt: {text}"),
            Prompt::SavedPrompt(id) => write!(f, "Saved Prompt ID: {id}"),
        }
    }
}

/// Prompt arguments - mutually exclusive prompt or saved-prompt.
/// The required constraint is enforced at the command level via ArgGroup.
#[derive(Debug, Clone, Args)]
#[group(multiple = false)]
pub struct PromptArg {
    /// Prompt for the agent to carry out.
    #[arg(long = "prompt", short = 'p')]
    pub prompt: Option<String>,
    /// The saved AI prompt to run, identified by id.
    #[arg(long = "saved-prompt")]
    pub saved_prompt: Option<String>,
}

impl PromptArg {
    pub fn to_prompt(&self) -> Option<Prompt> {
        match (self.prompt.as_ref(), self.saved_prompt.as_ref()) {
            (Some(prompt), None) => Some(Prompt::PlainText(prompt.clone())),
            (None, Some(saved_prompt)) => Some(Prompt::SavedPrompt(saved_prompt.clone())),
            _ => None,
        }
    }
}

/// Shared CLI args for controlling computer use capabilities.
#[derive(Debug, Clone, Args, Default)]
pub struct ComputerUseArgs {
    /// Enable computer use capabilities for this agent run.
    #[arg(long = "computer-use", conflicts_with = "no_computer_use")]
    pub computer_use: bool,

    /// Disable computer use capabilities for this agent run.
    #[arg(long = "no-computer-use", conflicts_with = "computer_use")]
    pub no_computer_use: bool,
}

impl ComputerUseArgs {
    /// Returns the computer use override based on CLI flags.
    /// - `Some(true)` if `--computer-use` was specified
    /// - `Some(false)` if `--no-computer-use` was specified
    /// - `None` if neither was specified (use default behavior)
    pub fn computer_use_override(&self) -> Option<bool> {
        match (self.computer_use, self.no_computer_use) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }
}

/// Hidden variant of [`ComputerUseArgs`] for commands where computer use flags
/// should be accepted but not shown in help output.
#[derive(Debug, Clone, Args, Default)]
pub struct HiddenComputerUseArgs {
    /// Enable computer use capabilities for this agent run.
    #[arg(long = "computer-use", conflicts_with = "no_computer_use", hide = true)]
    pub computer_use: bool,

    /// Disable computer use capabilities for this agent run.
    #[arg(long = "no-computer-use", conflicts_with = "computer_use", hide = true)]
    pub no_computer_use: bool,
}

impl HiddenComputerUseArgs {
    pub fn computer_use_override(&self) -> Option<bool> {
        match (self.computer_use, self.no_computer_use) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }
}
const HARNESS_VALUE_VARIANTS: [Harness; 7] = [
    Harness::Oz,
    Harness::Claude,
    Harness::OpenCode,
    Harness::Gemini,
    Harness::Codex,
    Harness::Pi,
    Harness::Antigravity,
];

/// The execution harness for an agent run.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    /// Use Warp's built-in MAA infrastructure (default).
    #[default]
    Oz,
    /// Delegate to the `claude` CLI.
    Claude,
    /// Delegate to the `opencode` CLI.
    OpenCode,
    /// Delegate to the `gemini` CLI.
    Gemini,
    /// Delegate to the `codex` CLI.
    Codex,
    Pi,
    Antigravity,
    /// A harness produced by a newer client/server that this client doesn't
    /// recognize. Surfaced via deserialization fallbacks (e.g. unknown GraphQL
    /// enum values, unknown `harness_type` strings); never selectable from the
    /// CLI or harness dropdown.
    #[serde(other)]
    Unknown,
}

impl ValueEnum for Harness {
    fn value_variants<'a>() -> &'a [Self] {
        &HARNESS_VALUE_VARIANTS
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        let mut pv = match self {
            Harness::Oz => {
                PossibleValue::new("oz").help("Use Warp's built-in MAA infrastructure (default)")
            }
            Harness::Claude => PossibleValue::new("claude")
                .alias("claude-code")
                .help("Delegate to the `claude` CLI"),
            Harness::OpenCode => PossibleValue::new("opencode")
                .alias("open-code")
                .help("Delegate to the `opencode` CLI"),
            Harness::Gemini => PossibleValue::new("gemini").help("Delegate to the `gemini` CLI"),
            Harness::Codex => PossibleValue::new("codex").help("Delegate to the `codex` CLI"),
            Harness::Pi => PossibleValue::new("pi"),
            Harness::Antigravity => PossibleValue::new("antigravity"),
            Harness::Unknown => return None,
        };
        if !self.should_display_in_help_text() {
            pv = pv.hide(true);
        }
        Some(pv)
    }
}

impl Harness {
    pub fn parse_orchestration_harness(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase().replace('_', "-");
        <Self as ValueEnum>::from_str(&normalized, true).ok()
    }

    pub fn parse_local_child_harness(value: &str) -> Option<Self> {
        match Self::parse_orchestration_harness(value) {
            Some(harness @ (Self::Claude | Self::OpenCode | Self::Codex)) => Some(harness),
            Some(Self::Oz)
            | Some(Self::Gemini)
            | Some(Self::Pi)
            | Some(Self::Antigravity)
            | Some(Self::Unknown)
            | None => None,
        }
    }

    /// Whether this harness is surfaced to users in CLI `--help` for cloud runs
    /// (`oz agent run-cloud --harness`). Only the harnesses that are generally
    /// available for cloud runs are shown; gemini and opencode aren't available
    /// yet, so they're hidden from help. Update this when a harness becomes GA
    /// for cloud.
    ///
    /// This is the single source of truth for the `ValueEnum` help text; the
    /// per-variant `#[value(hide = ...)]` attributes are no longer used. It does
    /// not affect runtime acceptance — the server decides which harnesses are
    /// actually runnable.
    pub fn should_display_in_help_text(self) -> bool {
        match self {
            Self::Oz | Self::Claude | Self::Codex => true,
            Self::OpenCode | Self::Gemini | Self::Pi | Self::Antigravity | Self::Unknown => false,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Oz => "Warp Agent",
            Self::Claude => "Claude Code",
            Self::OpenCode => "OpenCode",
            Self::Gemini => "Gemini CLI",
            Self::Codex => "Codex",
            Self::Pi => "Pi",
            Self::Antigravity => "Antigravity",
            Self::Unknown => "Unknown",
        }
    }

    /// Parses a harness config-name string (the lowercase name written into
    /// `HarnessConfig::harness_type` by the spawner, e.g. `"claude"`, `"gemini"`, `"oz"`)
    /// into a [`Harness`] variant. Inverse of [`Harness::config_name`]. Returns `None` for
    /// unrecognized names so callers can distinguish a future-server harness from a
    /// round-tripped [`Harness::Unknown`]; callers that want to fall back to `Unknown`
    /// should `.unwrap_or(Harness::Unknown)`. UI surfaces should treat `Unknown` as a
    /// non-Oz, non-runnable harness.
    pub fn from_config_name(name: &str) -> Option<Self> {
        match name {
            "oz" => Some(Harness::Oz),
            "claude" => Some(Harness::Claude),
            "opencode" => Some(Harness::OpenCode),
            "gemini" => Some(Harness::Gemini),
            "codex" => Some(Harness::Codex),
            "pi" => Some(Harness::Pi),
            "antigravity" => Some(Harness::Antigravity),
            "unknown" => Some(Harness::Unknown),
            _ => None,
        }
    }

    /// Canonical config name for this harness (the lowercase string written into
    /// `HarnessConfig::harness_type`). Inverse of [`Harness::from_config_name`].
    /// The exhaustive match here forces every new [`Harness`] variant to declare a
    /// canonical name, which prevents `from_config_name` from silently falling back to
    /// `Unknown` when a new variant is added.
    pub fn config_name(self) -> &'static str {
        match self {
            Harness::Oz => "oz",
            Harness::Claude => "claude",
            Harness::OpenCode => "opencode",
            Harness::Gemini => "gemini",
            Harness::Codex => "codex",
            Harness::Pi => "pi",
            Harness::Antigravity => "antigravity",
            Harness::Unknown => "unknown",
        }
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.config_name())
    }
}

/// How the agent driver talks to a third-party harness.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Default, ValueEnum)]
pub enum HarnessTransport {
    /// Run the harness CLI interactively inside the driver's terminal session.
    #[default]
    Pty,
    /// Spawn the harness as a child process and drive it over the Agent Client Protocol.
    Acp,
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;

/// Profile subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum AgentProfileCommand {
    /// List available agent profiles.
    List,
}

/// Agent-related subcommands.
#[derive(Debug, Clone, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum AgentCommand {
    /// Run a new Warp Agent.
    Run(RunAgentArgs),
    /// Dispatch a cloud agent.
    RunCloud(RunCloudArgs),
    /// Prepare a pre-warmed sandbox and wait for it to be claimed.
    RunCloudStandby(RunCloudStandbyArgs),
    /// Manage agent profiles.
    #[command(subcommand)]
    Profile(AgentProfileCommand),
    /// List all available agents.
    List(AgentListArgs),
    /// Get details of an agent.
    Get(AgentGetArgs),
    /// Create a new agent.
    Create(AgentCreateArgs),
    /// Update an existing agent.
    Update(AgentUpdateArgs),
    /// Delete an agent.
    Delete(AgentDeleteArgs),
    /// List available agent skills.
    Skills(ListAgentSkillsArgs),
}

impl AgentCommand {
    pub(crate) fn as_str_for_tracing(&self) -> &'static str {
        match self {
            AgentCommand::Run(_) => "agent run",
            AgentCommand::RunCloud(_) => "agent run-cloud",
            AgentCommand::RunCloudStandby(_) => "agent run-cloud-standby",
            AgentCommand::Profile(_) => "agent profile",
            AgentCommand::List(_) => "agent list",
            AgentCommand::Get(_) => "agent get",
            AgentCommand::Create(_) => "agent create",
            AgentCommand::Update(_) => "agent update",
            AgentCommand::Delete(_) => "agent delete",
            AgentCommand::Skills(_) => "agent skills",
        }
    }
}

/// Identifies the allocated sandbox to prepare without starting an agent task.
#[derive(Debug, Clone, Args)]
pub struct RunCloudStandbyArgs {
    /// UID of the pre-warmed sandbox row this container was allocated for.
    #[arg(long = "standby-id", value_name = "ID")]
    pub standby_id: String,
    /// Override the pre-warmed sandbox control origin.
    #[arg(
        long = "prewarmed-sandbox-control-url",
        hide = true,
        env = "WARP_PREWARMED_SANDBOX_CONTROL_URL"
    )]
    pub prewarmed_sandbox_control_url: Option<String>,
}

#[derive(Debug, Clone, Args)]
#[command(
    visible_alias = "r",
    group(
        clap::ArgGroup::new("prompt_group")
            .required(true)
            .multiple(true)
            .args(["prompt", "saved_prompt", "task_id", "skill"])
    )
)]
pub struct RunAgentArgs {
    #[command(flatten)]
    pub prompt_arg: PromptArg,
    #[command(flatten)]
    pub team_selection: TeamSelection,

    #[command(flatten)]
    pub model: ModelArgs,

    #[command(flatten)]
    pub config_file: ConfigFileArgs,

    /// Use a skill as the base prompt for the agent.
    ///
    /// Format: `skill_name`, `repo:skill_name`, or `org/repo:skill_name`
    ///
    /// Skills are searched in `.agents/skills/`, `.warp/skills/`, `.claude/skills/`, and `.codex/skills/` directories.
    /// If a repo is specified, searches only that repo. If org is also specified,
    /// validates the repo's git remote matches the expected org.
    ///
    /// When used with --prompt, the skill provides the base context and the prompt is the task.
    ///
    /// To automate a skill on a schedule, use `oz schedule create --skill <SKILL>`.
    #[arg(long = "skill", value_name = "SKILL")]
    pub skill: Option<SkillSpec>,

    /// Name for this agent task.
    #[arg(long = "name", short = 'n')]
    pub name: Option<String>,
    /// Working directory for the agent
    #[arg(short = 'C', long = "cwd")]
    pub cwd: Option<PathBuf>,
    /// Display agent progress in the Warp interface.
    #[arg(long = "gui", hide = true)]
    pub gui: bool,
    #[command(flatten)]
    pub share: ShareArgs,
    /// MCP servers to start before executing the agent.
    ///
    /// Can be specified as:
    /// - A path to a JSON file containing MCP configuration
    /// - Inline JSON with MCP server configuration
    ///
    /// Can be specified multiple times to include multiple servers.
    #[arg(long = "mcp", value_name = "SPEC")]
    pub mcp_specs: Vec<MCPSpec>,
    /// LEGACY: MCP servers to start before executing the agent, identified by UUID.
    #[arg(long = "mcp-server", value_name = "UUID", hide = true)]
    pub mcp_servers: Vec<uuid::Uuid>,
    /// Fail the run when any requested MCP server fails to start.
    ///
    /// By default, MCP servers that don't start within the startup timeout are
    /// skipped and the agent runs without their tools.
    #[arg(long = "strict-mcp-startup")]
    pub strict_mcp_startup: bool,
    /// Maximum time to wait for requested MCP servers to start (e.g. `30s`, `1m`).
    #[arg(long = "mcp-startup-timeout", value_name = "DURATION")]
    pub mcp_startup_timeout: Option<humantime::Duration>,
    /// Cloud environment to use, identified by ID.
    #[arg(long = "environment", short = 'e', value_name = "ID")]
    pub environment: Option<String>,

    /// Keep the agent's session open after the conversation completes.
    ///
    /// This is useful when you want to keep the session alive for follow-up interactions.
    ///
    /// You can optionally provide a duration (e.g. `--idle-on-complete 10m`).
    #[arg(
        long = "idle-on-complete",
        value_name = "DURATION",
        num_args = 0..=1,
        default_missing_value = "45m",
        hide = true
    )]
    pub idle_on_complete: Option<humantime::Duration>,

    /// Keep the session open for inspection if environment setup fails before an agent turn starts.
    /// Runtime conversation and harness failures exit immediately.
    ///
    /// Viewer input refreshes the inspection window. Debug turns hold it open until they settle.
    ///
    /// Deliberately separate from `--idle-on-complete`, which covers the success/blocked/cancelled
    /// lifecycle. Neither flag is a fallback for the other.
    ///
    /// Cloud workers set this through `OZ_IDLE_ON_FAIL` rather than the flag, so that a pinned
    /// CLI predating this option ignores it instead of rejecting an unknown argument.
    ///
    /// You can optionally provide a duration (e.g. `--idle-on-fail 10m`).
    #[arg(
        long = "idle-on-fail",
        value_name = "DURATION",
        num_args = 0..=1,
        default_missing_value = "15m",
        hide = true
    )]
    pub idle_on_fail: Option<humantime::Duration>,
    #[arg(long = "legacy-idle-on-fail-env", env = "OZ_IDLE_ON_FAIL", hide = true)]
    pub idle_on_fail_env: Option<humantime::Duration>,

    #[command(flatten)]
    pub snapshot: SnapshotArgs,
    /// Identifier for the task that spawned this agent, used to report progress.
    ///
    /// When `--conversation` is omitted, the conversation id is read off the server-side
    /// task metadata. Some worker follow-up call sites still pass both flags, so keep
    /// accepting the compatibility shape until all producers have been updated.
    #[arg(long = "task-id", hide = true, conflicts_with_all = ["prompt", "saved_prompt", "file"])]
    pub task_id: Option<String>,
    /// Execution whose server-owned settings configure this task launch.
    #[arg(
        long = "execution-id",
        env = "WARP_EXECUTION_ID",
        hide = true,
        requires = "task_id"
    )]
    pub execution_id: Option<String>,

    /// Whether we are running the agent in a sandboxed environment.
    #[arg(long = "sandboxed", hide = true)]
    pub sandboxed: bool,
    /// IAM role ARN to use for federated AWS Bedrock credentials for this run.
    #[arg(
        long = "bedrock-inference-role",
        value_name = "ROLE_ARN",
        requires = "bedrock_role_region",
        hide = true
    )]
    pub bedrock_inference_role: Option<String>,

    /// AWS region to use for the STS `AssumeRoleWithWebIdentity` call that
    /// mints federated Bedrock credentials. Required together with
    /// `--bedrock-inference-role`.
    #[arg(
        long = "bedrock-role-region",
        value_name = "REGION",
        requires = "bedrock_inference_role",
        hide = true
    )]
    pub bedrock_role_region: Option<String>,

    /// GCP project ID for federated Google Vertex AI inference.
    #[arg(
        long = "vertex-inference-project",
        value_name = "PROJECT_ID",
        requires_all = [
            "vertex_inference_location",
            "vertex_inference_project_number",
            "vertex_inference_pool_id",
            "vertex_inference_provider_id",
        ],
        hide = true
    )]
    pub vertex_inference_project: Option<String>,

    /// GCP location for federated Google Vertex AI inference.
    #[arg(
        long = "vertex-inference-location",
        value_name = "LOCATION",
        requires = "vertex_inference_project",
        hide = true
    )]
    pub vertex_inference_location: Option<String>,

    /// GCP project number hosting the Workload Identity Pool for Vertex AI inference.
    #[arg(
        long = "vertex-inference-project-number",
        value_name = "PROJECT_NUMBER",
        requires = "vertex_inference_project",
        hide = true
    )]
    pub vertex_inference_project_number: Option<String>,

    /// GCP Workload Identity Pool ID for Vertex AI inference.
    #[arg(
        long = "vertex-inference-pool-id",
        value_name = "POOL_ID",
        requires = "vertex_inference_project",
        hide = true
    )]
    pub vertex_inference_pool_id: Option<String>,

    /// GCP Workload Identity Pool Provider ID for Vertex AI inference.
    #[arg(
        long = "vertex-inference-provider-id",
        value_name = "PROVIDER_ID",
        requires = "vertex_inference_project",
        hide = true
    )]
    pub vertex_inference_provider_id: Option<String>,

    /// Optional GCP service account email to impersonate for Vertex AI inference.
    #[arg(
        long = "vertex-inference-service-account",
        value_name = "EMAIL",
        requires = "vertex_inference_project",
        hide = true
    )]
    pub vertex_inference_service_account: Option<String>,

    #[command(flatten)]
    pub computer_use: HiddenComputerUseArgs,

    /// Continue an existing cloud conversation by ID.
    #[arg(long = "conversation", value_name = "ID")]
    pub conversation: Option<String>,

    /// Agent profile to configure the terminal session.
    #[arg(long = "profile", value_name = "ID")]
    pub profile: Option<String>,

    /// Execution harness for the agent run.
    ///
    /// "oz" (default) uses Warp Agent.
    /// "claude" delegates to the `claude` CLI.
    #[arg(long = "harness", value_name = "HARNESS", default_value_t = Harness::Oz, hide = true)]
    pub harness: Harness,

    /// How to drive a third-party harness. Unset means the harness's interactive CLI runs in the
    /// terminal session; `acp` drives the harness over the Agent Client Protocol instead. Has no
    /// effect on the `oz` harness.
    ///
    /// Cloud workers set this through `WARP_HARNESS_TRANSPORT` rather than the flag, so a pinned
    /// CLI predating this option ignores it instead of rejecting an unknown argument.
    #[arg(
        long = "harness-transport",
        value_name = "TRANSPORT",
        env = "WARP_HARNESS_TRANSPORT",
        hide = true
    )]
    pub harness_transport: Option<HarnessTransport>,

    /// Skip the initial LLM turn for this run. Used by the empty-prompt cloud-handoff
    /// path so the cloud agent comes up ready for follow-up without hallucinating a
    /// response against an empty user message.
    ///
    /// Requires `--idle-on-complete` to also be set: with the initial turn skipped, the
    /// driver has nothing to drive a completion event, so the process would exit
    /// immediately on success without an idle window for the user's follow-up to arrive.
    #[arg(
        long = "skip-initial-turn",
        hide = true,
        requires_all = ["task_id", "idle_on_complete"],
        conflicts_with_all = ["prompt", "saved_prompt", "file"]
    )]
    pub skip_initial_turn: bool,

    #[arg(long = "configure-git-credentials-with-github", hide = true, requires_all = ["task_id"])]
    pub configure_git_credentials_with_github: bool,

    /// Repository preparation override supplied by the server for this task.
    #[arg(
        long = "repository-head-override-json",
        value_name = "JSON",
        action = clap::ArgAction::Append,
        requires = "task_id",
        hide = true
    )]
    pub repository_preparation_overrides: Vec<RepositoryPreparationOverride>,

    /// Remove the origin remote from environment repositories after setup.
    #[arg(long = "remove-repository-origins", requires = "task_id", hide = true)]
    pub remove_repository_origins: bool,
}

impl RunAgentArgs {
    pub fn effective_idle_on_fail(&self) -> Option<humantime::Duration> {
        self.idle_on_fail.or(self.idle_on_fail_env)
    }

    /// Combine `mcp_specs` with legacy `mcp_servers` (UUIDs) into a single list.
    pub fn all_mcp_specs(&self) -> Vec<MCPSpec> {
        let mut specs = self.mcp_specs.clone();
        specs.extend(self.mcp_servers.iter().cloned().map(MCPSpec::Uuid));
        specs
    }
}

#[derive(Debug, Clone, Args)]
pub struct SnapshotArgs {
    /// Disable the end-of-run workspace snapshot upload.
    #[arg(long = "no-snapshot")]
    pub no_snapshot: bool,

    /// Maximum time to wait for the end-of-run snapshot upload.
    #[arg(long = "snapshot-upload-timeout", value_name = "DURATION")]
    pub snapshot_upload_timeout: Option<humantime::Duration>,

    /// Maximum time to wait for the declarations script before uploading the snapshot.
    #[arg(long = "snapshot-script-timeout", value_name = "DURATION")]
    pub snapshot_script_timeout: Option<humantime::Duration>,
}

#[derive(Debug, Clone, Args)]
#[command(
    name = "run-cloud",
    visible_alias = "ra",
    alias = "run-ambient",
    group(
        clap::ArgGroup::new("prompt_group")
            .required(true)
            .multiple(true)
            .args(["prompt", "saved_prompt", "skill"])
    )
)]
pub struct RunCloudArgs {
    #[command(flatten)]
    pub prompt_arg: PromptArg,

    #[command(flatten)]
    pub model: ModelArgs,

    #[command(flatten)]
    pub config_file: ConfigFileArgs,

    /// Use a skill as the base prompt for the agent.
    ///
    /// Format: `skill_name`, `repo:skill_name`, or `org/repo:skill_name`
    ///
    /// Skills are searched in `.agents/skills/`, `.warp/skills/`, `.claude/skills/`, and `.codex/skills/` directories.
    /// If a repo is specified, searches only that repo. If org is also specified,
    /// validates the repo's git remote matches the expected org.
    ///
    /// When used with --prompt, the skill provides the base context and the prompt is the task.
    ///
    /// To automate a skill on a schedule, use `oz schedule create --skill <SKILL>`.
    #[arg(long = "skill", value_name = "SKILL")]
    pub skill: Option<SkillSpec>,

    /// Name for this agent task.
    #[arg(long = "name", short = 'n')]
    pub name: Option<String>,

    /// Title for this agent task and its conversation.
    ///
    /// Unlike `--name`, which sets the agent configuration name, `--title`
    /// controls the task and conversation title shown for the run. When
    /// spawning a factory sibling, pass the child task title here.
    #[arg(long = "title", value_name = "TITLE")]
    pub title: Option<String>,

    /// Run ID of the parent run that is spawning this run.
    ///
    /// Setting this makes the new run an orchestration child of the given
    /// parent: it inherits the parent's lineage (depth, root run) and scope,
    /// is attributed to the ORCHESTRATION source, and is tracked on the parent
    /// run. Pass the current run ID when a factory foreman spawns a sibling.
    #[arg(long = "parent-run-id", value_name = "RUN_ID")]
    pub parent_run_id: Option<String>,

    /// MCP servers to start before executing the agent.
    ///
    /// Can be specified as:
    /// - A path to a JSON file containing MCP configuration
    /// - Inline JSON with MCP server configuration
    ///
    /// Can be specified multiple times to include multiple servers.
    #[arg(long = "mcp", value_name = "SPEC")]
    pub mcp_specs: Vec<MCPSpec>,

    /// The environment to run this ambient agent in.
    #[command(flatten)]
    pub environment: EnvironmentCreateArgs,

    /// Runner to use for this agent's compute (docker image, instance size,
    /// setup commands), identified by ID. Overrides the environment's default runner.
    #[arg(long = "runner", value_name = "ID")]
    pub runner: Option<String>,

    /// Open the agent's session in Warp once it's available.
    #[arg(long = "open")]
    pub open: bool,

    /// Continue an existing cloud conversation by ID.
    #[arg(long = "conversation", value_name = "ID")]
    pub conversation: Option<String>,

    #[command(flatten)]
    pub scope: ObjectScope,

    /// UID of the agent to execute this run as.
    ///
    /// This will apply the agent's configuration, such
    /// as its skills and base model, and attribute
    /// credit usage back to the agent.
    #[arg(long = "agent", value_name = "UID")]
    pub agent_uid: Option<String>,

    /// Where this job should be hosted. Setting "warp" runs it on Warp's infrastructure. Any other
    /// value is treated is a self-hosted job and the value will be matched with the self-hosted
    /// worker's name.
    #[arg(long = "host", value_name = "WORKER_ID")]
    pub worker_host: Option<String>,

    /// Path to a file to attach to the agent query.
    ///
    /// Can be specified multiple times to attach multiple files (maximum 25).
    ///
    /// Example: --attach file1.png --attach file2.txt
    #[arg(
        long = "attach",
        value_name = "PATH",
        num_args = 1,
        action = clap::ArgAction::Append,
        value_parser = clap::value_parser!(PathBuf),
    )]
    pub attachment_paths: Vec<PathBuf>,

    #[command(flatten)]
    pub computer_use: ComputerUseArgs,
    #[command(flatten)]
    pub snapshot: SnapshotArgs,

    /// Execution harness for the agent run.
    ///
    /// "oz" (the default) runs on Warp's built-in agent infrastructure. Other
    /// values delegate the run to an external agent CLI; see the possible
    /// values below.
    #[arg(long = "harness", value_name = "HARNESS", default_value_t = Harness::Oz)]
    pub harness: Harness,

    /// Name of a managed secret used to authenticate the Claude Code harness.
    ///
    /// Only valid with `--harness claude`. The secret is resolved server-side
    /// and injected into the agent container.
    ///
    /// If you don't have one yet, create it with
    /// `oz secret create claude api-key <NAME>` (run
    /// `oz secret create claude --help` for other credential types), then pass
    /// that <NAME> here.
    #[arg(long = "claude-auth-secret", value_name = "NAME")]
    pub claude_auth_secret: Option<String>,

    /// Name of a managed secret used to authenticate the Codex harness.
    ///
    /// Only valid with `--harness codex`. The secret is resolved server-side
    /// and injected into the agent container.
    ///
    /// If you don't have one yet, create it with
    /// `oz secret create codex api-key <NAME>`, then pass that <NAME> here.
    #[arg(long = "codex-auth-secret", value_name = "NAME")]
    pub codex_auth_secret: Option<String>,
}

impl RunCloudArgs {
    /// Validates that the harness auth-secret flags are only supplied alongside
    /// their matching `--harness`. Returns a user-facing error message when a
    /// secret is provided for the wrong harness. Checked on run so a mismatched
    /// invocation fails fast with a clear message.
    pub fn validate_auth_secrets(&self) -> Result<(), String> {
        if self.claude_auth_secret.is_some() && self.harness != Harness::Claude {
            return Err("--claude-auth-secret is only valid with --harness claude.".to_string());
        }
        if self.codex_auth_secret.is_some() && self.harness != Harness::Codex {
            return Err("--codex-auth-secret is only valid with --harness codex.".to_string());
        }
        Ok(())
    }
}

/// Sort field for named agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentSortByArg {
    #[value(name = "name")]
    Name,
    #[value(name = "created-at")]
    CreatedAt,
}

/// Arguments for listing named agents.
#[derive(Debug, Clone, Args)]
pub struct AgentListArgs {
    #[command(flatten)]
    pub team_selection: TeamSelection,
    /// Sort field. Only supported for pretty, text, and ndjson output.
    #[arg(long = "sort-by", value_enum, value_name = "FIELD")]
    pub sort_by: Option<AgentSortByArg>,

    /// Sort direction. Only supported for pretty, text, and ndjson output.
    #[arg(long = "sort-order", value_enum, value_name = "DIR")]
    pub sort_order: Option<SortOrderArg>,

    /// JSON formatting configuration.
    #[command(flatten)]
    pub json_output: JsonOutput,
}

/// Arguments for getting a named agent.
#[derive(Debug, Clone, Args)]
pub struct AgentGetArgs {
    /// UID of the agent to get.
    pub uid: String,

    /// JSON formatting configuration.
    #[command(flatten)]
    pub json_output: JsonOutput,
}

/// Arguments for creating a named agent.
#[derive(Debug, Clone, Args)]
pub struct AgentCreateArgs {
    #[command(flatten)]
    pub team_selection: TeamSelection,
    /// Name of the agent.
    #[arg(long = "name", short = 'n')]
    pub name: String,

    /// Description of the agent.
    #[arg(long = "description")]
    pub description: Option<String>,

    /// Base prompt for runs of this agent.
    #[arg(long = "prompt", value_name = "TEXT")]
    pub prompt: Option<String>,

    /// Attach a secret to the agent. Repeat the flag for multiple secrets.
    #[arg(long = "secret", value_name = "NAME")]
    pub secrets: Vec<String>,

    /// Attach a skill to the agent. Repeat the flag for multiple skills.
    #[arg(long = "skill", value_name = "SKILL")]
    pub skills: Vec<String>,

    /// Base model for runs of this agent.
    #[arg(long = "base-model", value_name = "MODEL_ID")]
    pub base_model: Option<String>,

    /// Default cloud environment for runs of this agent.
    #[arg(long = "environment", short = 'e', value_name = "ENVIRONMENT_ID")]
    pub environment: Option<String>,

    /// JSON formatting configuration.
    #[command(flatten)]
    pub json_output: JsonOutput,
}

/// Arguments for updating a named agent.
#[derive(Debug, Clone, Args)]
pub struct AgentUpdateArgs {
    /// UID of the agent to update.
    pub uid: String,

    /// New name for the agent.
    #[arg(long = "name", short = 'n')]
    pub name: Option<String>,

    /// Replacement description for the agent.
    #[arg(long = "description", conflicts_with = "remove_description")]
    pub description: Option<String>,

    /// Remove the agent description.
    #[arg(long = "remove-description", conflicts_with = "description")]
    pub remove_description: bool,

    /// Add a secret to the agent. Repeat the flag for multiple secrets.
    #[arg(
        long = "add-secret",
        value_name = "NAME",
        conflicts_with = "remove_all_secrets"
    )]
    pub add_secrets: Vec<String>,

    /// Remove a secret from the agent. Repeat the flag for multiple secrets.
    #[arg(
        long = "remove-secret",
        value_name = "NAME",
        conflicts_with = "remove_all_secrets"
    )]
    pub remove_secrets: Vec<String>,

    /// Remove all secrets from the agent.
    #[arg(
        long = "remove-all-secrets",
        conflicts_with_all = ["add_secrets", "remove_secrets"]
    )]
    pub remove_all_secrets: bool,

    /// Add a skill to the agent. Repeat the flag for multiple skills.
    #[arg(
        long = "add-skill",
        value_name = "SKILL",
        conflicts_with = "remove_all_skills"
    )]
    pub add_skills: Vec<String>,

    /// Remove a skill from the agent. Repeat the flag for multiple skills.
    #[arg(
        long = "remove-skill",
        value_name = "SKILL",
        conflicts_with = "remove_all_skills"
    )]
    pub remove_skills: Vec<String>,

    /// Remove all skills from the agent.
    #[arg(
        long = "remove-all-skills",
        conflicts_with_all = ["add_skills", "remove_skills"]
    )]
    pub remove_all_skills: bool,

    /// Replacement base model for runs executed by this agent.
    #[arg(
        long = "base-model",
        value_name = "MODEL_ID",
        conflicts_with = "remove_base_model"
    )]
    pub base_model: Option<String>,

    /// Remove the agent base model.
    #[arg(long = "remove-base-model", conflicts_with = "base_model")]
    pub remove_base_model: bool,

    /// Replacement default cloud environment for runs executed by this agent.
    #[arg(
        long = "environment",
        short = 'e',
        value_name = "ENVIRONMENT_ID",
        conflicts_with = "remove_environment"
    )]
    pub environment: Option<String>,

    /// Remove the agent default environment.
    #[arg(long = "remove-environment", conflicts_with = "environment")]
    pub remove_environment: bool,

    /// Replacement base prompt for runs executed by this agent.
    #[arg(long = "prompt", value_name = "TEXT", conflicts_with = "remove_prompt")]
    pub prompt: Option<String>,

    /// Remove the agent base prompt.
    #[arg(long = "remove-prompt", conflicts_with = "prompt")]
    pub remove_prompt: bool,

    /// JSON formatting configuration.
    #[command(flatten)]
    pub json_output: JsonOutput,
}

/// Arguments for deleting a named agent.
#[derive(Debug, Clone, Args)]
pub struct AgentDeleteArgs {
    /// UID of the agent to delete.
    pub uid: String,
}

/// Arguments for listing available agent skills.
#[derive(Debug, Clone, Args)]
pub struct ListAgentSkillsArgs {
    #[command(flatten)]
    pub team_selection: TeamSelection,
    /// List skills from a specific GitHub repository.
    ///
    /// Format: `owner/repo` or `https://github.com/owner/repo`
    ///
    /// When provided, lists skills from this repo instead of from your environments.
    /// Any environments that include this repo will still be shown in the results.
    #[arg(long = "repo", short = 'r', value_name = "REPO")]
    pub repo: Option<String>,
}
