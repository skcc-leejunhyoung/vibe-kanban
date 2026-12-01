// SDK submodules
pub mod client;
pub mod protocol;
pub mod slash_commands;
pub mod types;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;
use ts_rs::TS;
use workspace_utils::{
    approvals::{ApprovalStatus, QuestionStatus},
    command_ext::GroupSpawnNoWindowExt,
    diff::create_unified_diff,
    log_msg::LogMsg,
    msg_store::MsgStore,
    path::make_path_relative,
    stream_lines::LinesStreamExt,
};

use self::{
    client::{
        AUTO_APPROVE_CALLBACK_ID, ClaudeAgentClient, STOP_GIT_CHECK_CALLBACK_ID,
        TOOL_APPROVAL_CALLBACK_ID,
    },
    protocol::ProtocolPeer,
    types::{ControlRequestType, ControlResponseType, PermissionMode},
};
use crate::{
    approvals::ExecutorApprovalService,
    command::{CmdOverrides, CommandBuildError, CommandBuilder, CommandParts, apply_overrides},
    env::ExecutionEnv,
    executors::{
        AppendPrompt, AvailabilityInfo, BaseCodingAgent, ExecutorError, SpawnedChild,
        StandardCodingAgentExecutor, codex::client::LogWriter, utils::reorder_slash_commands,
    },
    logs::{
        ActionType, AnsweredQuestion, AskUserQuestionItem, AskUserQuestionOption, FileChange,
        NormalizedEntry, NormalizedEntryError, NormalizedEntryType, SubagentControl,
        SubagentControlTarget, TodoItem, ToolStatus,
        plain_text_processor::PlainTextLogProcessor,
        utils::{
            EntryIndexProvider, ThrottledMsgStore, images,
            patch::{self, ConversationPatch, extract_normalized_entry_from_patch},
            shell_command_parsing::CommandCategory,
        },
    },
    model_selector::PermissionPolicy,
    profile::ExecutorConfig,
    stdout_dup::create_stdout_pipe_writer,
};

const SUPPRESSED_STDERR_PATTERNS: &[&str] = &[
    "[WARN] Fast mode requires the native binary",
    "permissions.allow entries from .claude/settings.json: this workspace has not been trusted",
    // Node deprecation notices from the launcher process. Never actionable for
    // a vibe-kanban user, and the second line is the first one's continuation.
    "[DEP0190]",
    "node --trace-deprecation",
];

/// Benign only when Claude Code Router is in play. Without the router both lines
/// carry real signal — the first means requests are billed against
/// `ANTHROPIC_API_KEY` instead of the subscription, the second means the
/// configured model name is wrong — so they stay visible in normal runs.
const CCR_SUPPRESSED_STDERR_PATTERNS: &[&str] = &[
    // CCR points the CLI at its local proxy via ANTHROPIC_BASE_URL/AUTH_TOKEN,
    // which unavoidably disables the claude.ai login path.
    "claude.ai connectors are disabled",
    // CCR addresses models as `provider,model`, which is absent from the CLI's
    // own catalog by design; the string is still forwarded and routed.
    "[claude-code:unrecognized_model]",
];

fn base_command(claude_code_router: bool) -> &'static str {
    if claude_code_router {
        "npx -y @musistudio/claude-code-router@1.0.66 code"
    } else {
        "claude"
    }
}

fn is_suppressed_stderr_line(line: &str, claude_code_router: bool) -> bool {
    SUPPRESSED_STDERR_PATTERNS
        .iter()
        .chain(
            claude_code_router
                .then_some(CCR_SUPPRESSED_STDERR_PATTERNS)
                .into_iter()
                .flatten(),
        )
        .any(|pattern| line.contains(pattern))
}

fn normalize_claude_stderr_logs(
    msg_store: Arc<MsgStore>,
    entry_index_provider: EntryIndexProvider,
    claude_code_router: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stderr = msg_store.stderr_chunked_stream().lines();

        let mut processor = PlainTextLogProcessor::builder()
            .normalized_entry_producer(|content: String| NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::ErrorMessage {
                    error_type: NormalizedEntryError::Other,
                },
                content: strip_ansi_escapes::strip_str(&content),
                metadata: None,
            })
            .time_gap(Duration::from_secs(2))
            .index_provider(entry_index_provider)
            .build();

        while let Some(Ok(line)) = stderr.next().await {
            if is_suppressed_stderr_line(&line, claude_code_router) {
                continue;
            }
            for patch in processor.process(line + "\n") {
                msg_store.push_patch(patch);
            }
        }
    })
}

use derivative::Derivative;
use strum_macros::{AsRefStr, EnumString};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema, AsRefStr, EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ClaudeEffort {
    Auto,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultracode,
}

#[derive(Derivative, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[derivative(Debug, PartialEq)]
pub struct ClaudeCode {
    #[serde(default)]
    pub append_prompt: AppendPrompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_router: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<bool>,
    /// Block the AskUserQuestion tool entirely (unattended runs). Auto keeps
    /// questions available while still bypassing tool approvals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dont_ask: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ClaudeEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dangerously_skip_permissions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_api_key: Option<bool>,
    /// When enabled, vibe-kanban automatically resumes this agent's session
    /// after its usage rate limit resets (sends a "continue" follow-up). This
    /// is the per-agent default for new sessions; it can be overridden per
    /// session from the workspace chat UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume_on_limit: Option<bool>,
    #[serde(flatten)]
    pub cmd: CmdOverrides,

    #[serde(skip)]
    #[ts(skip)]
    #[derivative(Debug = "ignore", PartialEq = "ignore")]
    approvals_service: Option<Arc<dyn ExecutorApprovalService>>,
}

impl ClaudeCode {
    pub async fn read_account_usage(
        &self,
    ) -> Result<Vec<crate::usage::AgentUsageWindow>, ExecutorError> {
        self.read_account_usage_with_timeout(Duration::from_secs(30))
            .await
    }

    async fn read_account_usage_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Vec<crate::usage::AgentUsageWindow>, ExecutorError> {
        let (status, stdout) = self
            .run_account_command(
                &[
                    "-p",
                    "/usage",
                    "--output-format",
                    "json",
                    "--safe-mode",
                    "--tools",
                    "",
                    "--strict-mcp-config",
                    "--mcp-config",
                    "{\"mcpServers\":{}}",
                    "--no-session-persistence",
                    "--max-budget-usd",
                    "0.000001",
                ],
                timeout,
            )
            .await?;
        let usage = if status.success() {
            crate::usage::parse_claude_usage(&stdout)
        } else {
            Err(ExecutorError::Io(std::io::Error::other(
                "Claude /usage unavailable",
            )))
        };
        // A signed-out CLI can return /cost text with a successful /usage envelope.
        if usage.is_err()
            && let Ok((_, auth)) = self
                .run_account_command(&["auth", "status"], timeout.min(Duration::from_secs(5)))
                .await
            && let Ok(auth) = serde_json::from_slice::<serde_json::Value>(&auth)
            && auth["loggedIn"] == false
        {
            return Err(ExecutorError::AuthRequired(
                "Claude Code login required".into(),
            ));
        }
        usage
    }

    async fn run_account_command(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> Result<(std::process::ExitStatus, Vec<u8>), ExecutorError> {
        let parts = CommandBuilder::new(
            self.cmd
                .base_command_override
                .as_deref()
                .unwrap_or("claude"),
        )
        .params(args.iter().copied())
        .build_initial()?;
        let (program, args) = parts.into_resolved().await?;
        let mut command = Command::new(program);
        command
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .current_dir(std::env::temp_dir());
        ExecutionEnv::new(Default::default(), false, String::new())
            .with_profile(&self.cmd)
            .apply_to_command(&mut command);
        // /usage's yearless wall times must have a known zone before normalization.
        command.env("TZ", "UTC");
        command.env_remove("CLAUDECODE");
        if self.disable_api_key.unwrap_or(false) {
            command.env_remove("ANTHROPIC_API_KEY");
        }
        let mut child = command.group_spawn_no_window()?;
        let result = tokio::time::timeout(timeout, async {
            let mut stdout = Vec::new();
            child
                .inner()
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("Claude /usage missing stdout"))?
                .read_to_end(&mut stdout)
                .await?;
            Ok::<_, std::io::Error>((child.wait().await?, stdout))
        })
        .await;
        // Keep the group handle until cleanup, even if the wrapper has already exited.
        workspace_utils::process::kill_process_group(&mut child).await?;
        result
            .map_err(|_| ExecutorError::Io(std::io::Error::other("Claude /usage timed out")))?
            .map_err(ExecutorError::Io)
    }

    async fn build_command_builder(&self) -> Result<CommandBuilder, CommandBuildError> {
        // If base_command_override is provided and claude_code_router is also set, log a warning
        if self.cmd.base_command_override.is_some() && self.claude_code_router.is_some() {
            tracing::warn!(
                "base_command_override is set, this will override the claude_code_router setting"
            );
        }

        let mut builder =
            CommandBuilder::new(base_command(self.claude_code_router.unwrap_or(false)))
                .params(["-p"]);

        let plan = self.plan.unwrap_or(false);
        let approvals = self.approvals.unwrap_or(false);
        if plan && approvals {
            tracing::warn!("Both plan and approvals are enabled. Plan will take precedence.");
        }
        if !plan && !approvals && self.dont_ask.unwrap_or(false) {
            builder = builder.extend_params(["--disallowedTools=AskUserQuestion"]);
        } else {
            // The stdio permission prompt is what routes AskUserQuestion (via the
            // PreToolUse "ask" hook decision) to the question UI, so plain Auto
            // needs it too.
            builder = builder.extend_params(["--permission-prompt-tool=stdio"]);
        }
        // The CLI only accepts later bypass mode changes when enabled at startup,
        // including Don't Ask profiles without --dangerously-skip-permissions.
        builder = builder.extend_params([format!(
            "--permission-mode={}",
            PermissionMode::BypassPermissions
        )]);
        if self.dangerously_skip_permissions.unwrap_or(false) {
            builder = builder.extend_params(["--dangerously-skip-permissions"]);
        }
        let router = self.claude_code_router.unwrap_or(false);
        if let Some(model) = &self.model {
            let model = if router {
                selector_model_id_to_ccr(model)
            } else {
                model.clone()
            };
            builder = builder.extend_params(["--model".to_string(), model]);
        }
        // Routed, the CLI still sends `output_config.effort`; CCR drops it unless
        // a provider transformer forwards it (e.g. as `reasoning_effort`).
        if let Some(effort) = &self.effort
            && effort != &ClaudeEffort::Auto
        {
            builder = builder.extend_params(["--effort", effort.as_ref()]);
        }
        if let Some(agent) = &self.agent {
            builder = builder.extend_params(["--agent", agent]);
        }
        builder = builder.extend_params([
            "--verbose",
            "--output-format=stream-json",
            "--input-format=stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
        ]);

        apply_overrides(builder, &self.cmd)
    }

    pub fn permission_mode(&self) -> PermissionMode {
        if self.plan.unwrap_or(false) {
            PermissionMode::Plan
        } else if self.approvals.unwrap_or(false) {
            PermissionMode::Default
        } else {
            PermissionMode::BypassPermissions
        }
    }

    pub fn get_hooks(&self) -> Option<serde_json::Value> {
        let mut hooks = serde_json::Map::new();

        // The Stop hook is always registered. It powers two behaviors in
        // ClaudeAgentClient::on_hook_callback:
        //   1. Background-task auto-resume: when the agent left a
        //      `run_in_background` task still running, we block the stop so the
        //      same process keeps going until the task finishes — no follow-up
        //      spawn, no lost background work.
        //   2. The optional uncommitted-changes commit reminder (only applied
        //      when commit_reminder is enabled on the client).
        hooks.insert(
            "Stop".to_string(),
            serde_json::json!([{
                "hookCallbackIds": [STOP_GIT_CHECK_CALLBACK_ID]
            }]),
        );

        // Add PreToolUse hooks based on plan/approvals settings
        if self.plan.unwrap_or(false) {
            hooks.insert(
                "PreToolUse".to_string(),
                serde_json::json!([
                    {
                        "matcher": "^(ExitPlanMode|AskUserQuestion)$",
                        "hookCallbackIds": [TOOL_APPROVAL_CALLBACK_ID],
                    },
                    {
                        "matcher": "^(?!(ExitPlanMode|AskUserQuestion)$).*",
                        "hookCallbackIds": [AUTO_APPROVE_CALLBACK_ID],
                    }
                ]),
            );
        } else if self.approvals.unwrap_or(false) {
            hooks.insert(
                "PreToolUse".to_string(),
                serde_json::json!([
                    {
                        "matcher": "^(?!(Glob|Grep|NotebookRead|Read|Task|TodoWrite)$).*",
                        "hookCallbackIds": [TOOL_APPROVAL_CALLBACK_ID],
                    }
                ]),
            );
        } else {
            hooks.insert(
                "PreToolUse".to_string(),
                serde_json::json!([
                    {
                        "matcher": "^AskUserQuestion$",
                        "hookCallbackIds": [TOOL_APPROVAL_CALLBACK_ID],
                    }
                ]),
            );
        }

        Some(serde_json::Value::Object(hooks))
    }

    fn compute_cmd_key(&self) -> String {
        // The router flag changes both the base command and the model catalog,
        // so it has to key the discovery cache alongside the cmd overrides.
        format!(
            "{}|ccr={}",
            serde_json::to_string(&self.cmd).unwrap_or_default(),
            self.claude_code_router.unwrap_or(false)
        )
    }
}

/// Claude Code Router addresses a model as `provider,model`, while the model
/// selector's wire format is `provider/model` (split on the *first* slash, so a
/// model id that itself contains slashes survives the round trip).
fn ccr_model_id_to_selector(id: &str) -> String {
    id.replacen(',', "/", 1)
}

fn selector_model_id_to_ccr(id: &str) -> String {
    id.replacen('/', ",", 1)
}

/// Subset of `~/.claude-code-router/config.json` we need to populate the model
/// selector. Everything else (API keys, transformers, …) stays CCR's business.
#[derive(Debug, Deserialize)]
struct CcrConfig {
    #[serde(default, rename = "Providers")]
    providers: Vec<CcrProvider>,
    #[serde(default, rename = "Router")]
    router: Option<CcrRouter>,
}

#[derive(Debug, Deserialize)]
struct CcrProvider {
    name: String,
    #[serde(default)]
    models: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CcrRouter {
    #[serde(default)]
    default: Option<String>,
}

fn ccr_config_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| home.join(".claude-code-router").join("config.json"))
}

fn permission_policies() -> Vec<PermissionPolicy> {
    vec![
        PermissionPolicy::Auto,
        PermissionPolicy::DontAsk,
        PermissionPolicy::Supervised,
        PermissionPolicy::Plan,
    ]
}

fn parse_ccr_model_selector(raw: &str) -> Option<crate::model_selector::ModelSelectorConfig> {
    use crate::model_selector::{ModelInfo, ModelProvider, ModelSelectorConfig, ReasoningOption};

    let config: CcrConfig = serde_json::from_str(raw).ok()?;
    let effort_options =
        ReasoningOption::from_names(slash_commands::CLAUDE_EFFORT_LEVELS.map(String::from));

    let providers: Vec<ModelProvider> = config
        .providers
        .iter()
        .filter(|provider| !provider.models.is_empty())
        .map(|provider| ModelProvider {
            id: provider.name.clone(),
            name: provider.name.clone(),
        })
        .collect();

    let models: Vec<ModelInfo> = config
        .providers
        .iter()
        .flat_map(|provider| {
            provider.models.iter().map(|model| ModelInfo {
                id: model.clone(),
                name: model.clone(),
                provider_id: Some(provider.name.clone()),
                // `--effort` only reaches the provider through a CCR transformer;
                // the Fast tier never applies to routed models.
                reasoning_options: effort_options.clone(),
                service_tiers: Vec::new(),
            })
        })
        .collect();

    if models.is_empty() {
        return None;
    }

    // An empty `Router.default` means "CCR decides"; surface no default so the
    // selector shows its own Default entry and we omit `--model` entirely.
    let default_model = config
        .router
        .and_then(|router| router.default)
        .filter(|value| !value.is_empty())
        .map(|value| ccr_model_id_to_selector(&value));

    Some(ModelSelectorConfig {
        providers,
        models,
        default_model,
        agents: vec![],
        permissions: permission_policies(),
    })
}

fn ccr_model_selector() -> Option<crate::model_selector::ModelSelectorConfig> {
    let raw = std::fs::read_to_string(ccr_config_path()?).ok()?;
    parse_ccr_model_selector(&raw)
}

fn default_discovered_options(
    claude_code_router: bool,
) -> crate::executor_discovery::ExecutorDiscoveredOptions {
    use crate::{
        executor_discovery::ExecutorDiscoveredOptions,
        model_selector::{ModelInfo, ModelSelectorConfig, ReasoningOption},
    };

    // With the router enabled every request is re-routed by CCR, so Claude's own
    // model list is not what actually answers. Offer CCR's catalog instead.
    let model_selector = if claude_code_router {
        ccr_model_selector().unwrap_or_else(|| ModelSelectorConfig {
            permissions: permission_policies(),
            ..Default::default()
        })
    } else {
        let effort_options =
            ReasoningOption::from_names(slash_commands::CLAUDE_EFFORT_LEVELS.map(String::from));

        let supports_effort = |id: &str| -> bool {
            id.contains("fable") || id.contains("opus") || id.contains("sonnet")
        };

        ModelSelectorConfig {
            providers: vec![],
            models: [
                ("fable", "Fable"),
                ("opus", "Opus"),
                ("sonnet", "Sonnet"),
                ("haiku", "Haiku"),
            ]
            .into_iter()
            .map(|(id, name)| ModelInfo {
                id: id.to_string(),
                name: name.to_string(),
                provider_id: None,
                reasoning_options: if supports_effort(id) {
                    effort_options.clone()
                } else {
                    vec![]
                },
                service_tiers: Vec::new(),
            })
            .collect(),
            default_model: Some("opus".to_string()),
            agents: vec![],
            permissions: permission_policies(),
        }
    };

    ExecutorDiscoveredOptions {
        model_selector,
        slash_commands: ClaudeCode::hardcoded_slash_commands(),
        loading_models: false,
        loading_agents: false,
        loading_slash_commands: false,
        error: None,
    }
}

fn apply_live_models(
    selector: &mut crate::model_selector::ModelSelectorConfig,
    live_models: Option<Vec<crate::model_selector::ModelInfo>>,
) -> bool {
    let Some(models) = live_models else {
        return false;
    };
    selector.default_model = models.first().map(|model| model.id.clone());
    selector.models = models;
    true
}

#[async_trait]
impl StandardCodingAgentExecutor for ClaudeCode {
    fn apply_overrides(&mut self, executor_config: &ExecutorConfig) {
        if let Some(model_id) = &executor_config.model_id {
            self.model = Some(model_id.clone());
        }
        if let Some(agent) = &executor_config.agent_id {
            self.agent = Some(agent.clone());
        }
        if let Some(reasoning_id) = &executor_config.reasoning_id {
            self.effort = reasoning_id.parse().ok();
        }
        if let Some(permission_policy) = executor_config.permission_policy.clone() {
            match permission_policy {
                PermissionPolicy::Plan => {
                    self.plan = Some(true);
                    self.approvals = Some(false);
                    self.dont_ask = Some(false);
                }
                PermissionPolicy::Supervised => {
                    self.plan = Some(false);
                    self.approvals = Some(true);
                    self.dont_ask = Some(false);
                }
                PermissionPolicy::Auto => {
                    self.plan = Some(false);
                    self.approvals = Some(false);
                    self.dont_ask = Some(false);
                }
                PermissionPolicy::DontAsk => {
                    self.plan = Some(false);
                    self.approvals = Some(false);
                    self.dont_ask = Some(true);
                }
            }
        }
    }

    fn use_approvals(&mut self, approvals: Arc<dyn ExecutorApprovalService>) {
        self.approvals_service = Some(approvals);
    }

    /// A one-shot print-mode run with no tools and no saved session, so the
    /// conversation and its history stay as they are. It sees the changes in
    /// the instructions, not the conversation.
    async fn generate_commit_message(
        &self,
        current_dir: &Path,
        _session_id: &str,
        instructions: &str,
        env: &ExecutionEnv,
    ) -> Result<Option<String>, ExecutorError> {
        // The router's command line is not a plain `claude -p`.
        if self.claude_code_router.unwrap_or(false) {
            return Ok(None);
        }
        let mut builder = CommandBuilder::new(base_command(false)).params([
            "-p",
            "--output-format=text",
            "--no-session-persistence",
            "--tools",
            "",
        ]);
        if let Some(model) = &self.model {
            builder = builder.extend_params(["--model".to_string(), model.clone()]);
        }
        let (program, args) = apply_overrides(builder, &self.cmd)?
            .build_initial()?
            .into_resolved()
            .await?;
        let mut command = Command::new(program);
        command
            .current_dir(current_dir)
            .env("NPM_CONFIG_LOGLEVEL", "error")
            .args(&args);
        env.clone()
            .with_profile(&self.cmd)
            .apply_to_command(&mut command);
        if self.disable_api_key.unwrap_or(false) {
            command.env_remove("ANTHROPIC_API_KEY");
        }
        super::utils::run_for_text(command, instructions, "Claude Code")
            .await
            .map(Some)
    }

    async fn spawn(
        &self,
        current_dir: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command_builder = self.build_command_builder().await?;
        let command_parts = command_builder.build_initial()?;
        self.spawn_internal(current_dir, prompt, command_parts, env)
            .await
    }

    async fn spawn_follow_up(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: &str,
        reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command_builder = self.build_command_builder().await?;

        let mut args = vec!["--resume".to_string(), session_id.to_string()];

        // --resume-session-at truncates Claude's conversation history to the specified
        // message and continues from there.
        if let Some(uuid) = reset_to_message_id {
            args.push("--resume-session-at".to_string());
            args.push(uuid.to_string());
        }

        let command_parts = command_builder.build_follow_up(&args)?;
        self.spawn_internal(current_dir, prompt, command_parts, env)
            .await
    }

    fn normalize_logs(
        &self,
        msg_store: Arc<MsgStore>,
        current_dir: &Path,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let entry_index_provider = EntryIndexProvider::start_from(&msg_store);

        // Process stdout logs (Claude's JSON output)
        let h1 = ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            current_dir,
            entry_index_provider.clone(),
            HistoryStrategy::Default,
        );

        // Process stderr logs
        let h2 = normalize_claude_stderr_logs(
            msg_store,
            entry_index_provider,
            self.claude_code_router.unwrap_or(false),
        );

        vec![h1, h2]
    }

    async fn discover_options(
        &self,
        workdir: Option<&Path>,
        repo_path: Option<&Path>,
    ) -> Result<futures::stream::BoxStream<'static, json_patch::Patch>, ExecutorError> {
        use crate::{
            executor_discovery::ExecutorConfigCacheKey,
            executors::utils::{ProbeSlot, acquire_discovery_probe, executor_options_cache},
        };

        let cache = executor_options_cache();
        let cmd_key = self.compute_cmd_key();
        let base_executor = BaseCodingAgent::ClaudeCode;
        let ccr = self.claude_code_router.unwrap_or(false);

        let (target_path, initial_options) = if let Some(wd) = workdir {
            let wd_buf = wd.to_path_buf();
            let target_key =
                ExecutorConfigCacheKey::new(Some(&wd_buf), cmd_key.clone(), base_executor);
            let provisional = cache
                .get_stale(&target_key)
                .or_else(|| {
                    repo_path.and_then(|rp| {
                        let rp_buf = rp.to_path_buf();
                        let repo_key = ExecutorConfigCacheKey::new(
                            Some(&rp_buf),
                            cmd_key.clone(),
                            base_executor,
                        );
                        cache.get_stale(&repo_key)
                    })
                })
                .or_else(|| {
                    let global_key =
                        ExecutorConfigCacheKey::new(None, cmd_key.clone(), base_executor);
                    cache.get_stale(&global_key)
                });
            (
                Some(wd.to_path_buf()),
                provisional
                    .map(|p| {
                        let mut opts = p.as_ref().clone();
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    })
                    .unwrap_or_else(|| {
                        let mut opts = default_discovered_options(ccr);
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    }),
            )
        } else if let Some(rp) = repo_path {
            let rp_buf = rp.to_path_buf();
            let target_key =
                ExecutorConfigCacheKey::new(Some(&rp_buf), cmd_key.clone(), base_executor);
            let global_key = ExecutorConfigCacheKey::new(None, cmd_key.clone(), base_executor);
            let provisional = cache
                .get_stale(&target_key)
                .or_else(|| cache.get_stale(&global_key));
            (
                Some(rp.to_path_buf()),
                provisional
                    .map(|p| {
                        let mut opts = p.as_ref().clone();
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    })
                    .unwrap_or_else(|| {
                        let mut opts = default_discovered_options(ccr);
                        opts.loading_models = true;
                        opts.loading_agents = true;
                        opts.loading_slash_commands = true;
                        opts
                    }),
            )
        } else {
            let global_key = ExecutorConfigCacheKey::new(None, cmd_key.clone(), base_executor);
            let mut opts = cache
                .get_stale(&global_key)
                .map(|cached| cached.as_ref().clone())
                .unwrap_or_else(|| default_discovered_options(ccr));
            opts.loading_models = true;
            opts.loading_agents = true;
            opts.loading_slash_commands = true;
            (None, opts)
        };

        let fallback_model_selector = initial_options.model_selector.clone();
        let initial_patch = patch::executor_discovered_options(initial_options);
        let probe_key =
            ExecutorConfigCacheKey::new(target_path.as_ref(), cmd_key.clone(), base_executor);

        let this = self.clone();
        let cmd_key_for_discovery = cmd_key.clone();

        let discovery_stream = async_stream::stream! {
            let discovery_path = target_path.as_deref().unwrap_or(Path::new(".")).to_path_buf();
            let mut final_options = default_discovered_options(ccr);
            final_options.model_selector = fallback_model_selector;

            // Share one CLI probe per catalog: a fresh cache entry is served
            // as-is, and concurrent callers for the same key wait for the
            // first probe instead of each spawning `claude`.
            let probe = match acquire_discovery_probe(&probe_key).await {
                ProbeSlot::Cached(cached) => {
                    yield patch::executor_discovered_options(
                        cached.as_ref().clone().with_loading(false),
                    );
                    return;
                }
                ProbeSlot::Probe(probe) => probe,
            };

            match this.discover_agents_and_slash_commands_initial(&discovery_path).await {
                Ok((mut agent_options, slash_commands_initial, plugins, live_models)) => {
                    // A CLI that exits before answering the initialize request
                    // yields an empty catalog; serving that from the cache for
                    // a whole TTL would hide the real one, so only cache when
                    // the CLI actually reported its models.
                    let cli_answered = live_models.is_some();
                    // Under the router the CLI still reports Anthropic's catalog,
                    // but CCR is what picks the model — advertise its providers.
                    if let Some(selector) = ccr.then(ccr_model_selector).flatten() {
                        final_options.model_selector.providers = selector.providers;
                        final_options.model_selector.models = selector.models;
                        final_options.model_selector.default_model = selector.default_model;
                    } else if !ccr {
                        apply_live_models(&mut final_options.model_selector, live_models);
                    }

                    let default_agents = [
                        "Bash",
                        "general-purpose",
                        "statusline-setup",
                        "Explore",
                        "Plan",
                    ];
                    agent_options.retain(|a| !default_agents.contains(&a.id.as_str()));
                    final_options.model_selector.agents = agent_options;

                    let defaults = Self::hardcoded_slash_commands();
                    let slash_commands = reorder_slash_commands(
                        [slash_commands_initial, defaults].concat()
                    );
                    final_options.slash_commands = Self::fill_slash_command_descriptions(
                        &discovery_path,
                        &plugins,
                        &slash_commands,
                    ).await;

                    if cli_answered {
                        let cache = executor_options_cache();
                        if let Some(path) = &target_path {
                            let target_cache_key = ExecutorConfigCacheKey::new(
                                Some(path),
                                cmd_key_for_discovery.clone(),
                                BaseCodingAgent::ClaudeCode,
                            );
                            cache.put(target_cache_key, final_options.clone());
                        }
                        let global_cache_key = ExecutorConfigCacheKey::new(
                            None,
                            cmd_key_for_discovery,
                            BaseCodingAgent::ClaudeCode,
                        );
                        cache.put(global_cache_key, final_options.clone());
                    }
                    // Cache written (or nothing worth caching): waiters for
                    // this key can be served now.
                    drop(probe);

                    yield patch::executor_discovered_options(final_options.with_loading(false));
                }
                Err(e) => {
                    drop(probe);
                    tracing::warn!("Failed to discover Claude Code options: {}", e);
                    yield patch::models_loaded();
                    yield patch::agents_loaded();
                    yield patch::slash_commands_loaded();
                    yield patch::discovery_error(e.to_string());
                }
            }
        };

        Ok(Box::pin(
            futures::stream::once(async move { initial_patch }).chain(discovery_stream),
        ))
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        use crate::model_selector::*;

        let permission_policy = if self.plan.unwrap_or(false) {
            PermissionPolicy::Plan
        } else if self.dangerously_skip_permissions.unwrap_or(false) {
            PermissionPolicy::Auto
        } else if self.approvals.unwrap_or(false) {
            PermissionPolicy::Supervised
        } else if self.dont_ask.unwrap_or(false) {
            PermissionPolicy::DontAsk
        } else {
            PermissionPolicy::Auto
        };

        ExecutorConfig {
            executor: BaseCodingAgent::ClaudeCode,
            variant: None,
            model_id: self.model.clone().or_else(|| {
                default_discovered_options(self.claude_code_router.unwrap_or(false))
                    .model_selector
                    .default_model
                    .clone()
            }),
            agent_id: None,
            reasoning_id: self.effort.as_ref().map(|e| e.as_ref().to_owned()),
            service_tier: None,
            sandbox_policy: None,
            permission_policy: Some(permission_policy),
        }
    }

    // MCP configuration methods

    fn default_mcp_config_path(&self) -> Option<std::path::PathBuf> {
        dirs::home_dir().map(|home| home.join(".claude.json"))
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        let auth_file_path = dirs::home_dir().map(|home| home.join(".claude.json"));

        if let Some(path) = auth_file_path
            && let Some(timestamp) = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
        {
            return AvailabilityInfo::LoginDetected {
                last_auth_timestamp: timestamp,
            };
        }
        AvailabilityInfo::NotFound
    }
}

/// Session-wide rules ride on the system prompt. Claude snapshots it into the
/// session on the first spawn and `--resume` ignores the flag (CLI 2.1.280), so
/// sessions started without it see the rules only in their earlier prompts. A
/// profile's own flag is extended rather than duplicated because a second
/// occurrence replaces the first.
fn append_system_prompt(args: &mut Vec<String>, env: &ExecutionEnv) {
    const FLAG: &str = "--append-system-prompt";
    if env.system_instructions.is_none() {
        return;
    }
    if let Some(index) = args.iter().position(|arg| arg == FLAG)
        && let Some(own) = args.get_mut(index + 1)
    {
        *own = env.with_system_instructions(Some(own)).unwrap_or_default();
    } else if let Some(arg) = args
        .iter_mut()
        .find(|arg| arg.starts_with(&format!("{FLAG}=")))
    {
        let own = &arg[FLAG.len() + 1..];
        *arg = format!(
            "{FLAG}={}",
            env.with_system_instructions(Some(own)).unwrap_or_default()
        );
    } else if let Some(rules) = env.with_system_instructions(None) {
        args.extend([FLAG.to_string(), rules]);
    }
}

impl ClaudeCode {
    async fn spawn_internal(
        &self,
        current_dir: &Path,
        prompt: &str,
        command_parts: CommandParts,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let (program_path, mut args) = command_parts.into_resolved().await?;
        append_system_prompt(&mut args, env);
        let combined_prompt = self.append_prompt.combine_prompt(prompt);

        let mut command = Command::new(program_path);
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(current_dir)
            .env("NPM_CONFIG_LOGLEVEL", "error")
            .args(&args);

        env.clone()
            .with_profile(&self.cmd)
            .apply_to_command(&mut command);

        if self.effort == Some(ClaudeEffort::Auto) {
            command.env("CLAUDE_CODE_EFFORT_LEVEL", "auto");
        }

        // Remove ANTHROPIC_API_KEY if disable_api_key is enabled
        if self.disable_api_key.unwrap_or(false) {
            command.env_remove("ANTHROPIC_API_KEY");
            tracing::info!("ANTHROPIC_API_KEY removed from environment");
        }

        let mut child = command.group_spawn_no_window()?;
        let child_stdout = child.inner().stdout.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Claude Code missing stdout"))
        })?;
        let child_stdin =
            child.inner().stdin.take().ok_or_else(|| {
                ExecutorError::Io(std::io::Error::other("Claude Code missing stdin"))
            })?;

        let new_stdout = create_stdout_pipe_writer(&mut child)?;
        let permission_mode = self.permission_mode();
        let hooks = self.get_hooks();

        // Create cancellation token for graceful shutdown
        let cancel = CancellationToken::new();

        // Set up the SDK client with control protocol; the peer is created here
        // so its clone can be handed to the container for live subagent control.
        let prompt_clone = combined_prompt.clone();
        let approvals_clone = self.approvals_service.clone();
        let repo_context = env.repo_context.clone();
        let commit_reminder = env.commit_reminder;
        let commit_reminder_prompt = env.commit_reminder_prompt.clone();
        let cancel_for_task = cancel.clone();
        let log_writer = LogWriter::new(new_stdout);
        let client = ClaudeAgentClient::new(
            log_writer.clone(),
            approvals_clone,
            repo_context,
            commit_reminder,
            commit_reminder_prompt,
            cancel_for_task.clone(),
        );
        let protocol_peer =
            ProtocolPeer::spawn(child_stdin, child_stdout, client.clone(), cancel_for_task);
        let subagent_handle = Some(crate::executors::SubagentLiveHandle::ClaudeCode(
            protocol_peer.clone(),
        ));
        tokio::spawn(async move {
            // Initialize control protocol
            if let Err(e) = protocol_peer.initialize(hooks).await {
                tracing::error!("Failed to initialize control protocol: {e}");
                let _ = log_writer
                    .log_raw(&format!("Error: Failed to initialize - {e}"))
                    .await;
                return;
            }

            if let Err(e) = protocol_peer.set_permission_mode(permission_mode).await {
                tracing::warn!("Failed to set permission mode to {permission_mode}: {e}");
            }

            // Send user message
            if let Err(e) = protocol_peer.send_user_message(prompt_clone).await {
                tracing::error!("Failed to send prompt: {e}");
                let _ = log_writer
                    .log_raw(&format!("Error: Failed to send prompt - {e}"))
                    .await;
            }
        });

        Ok(SpawnedChild {
            child,
            exit_signal: None,
            cancel: Some(cancel),
            subagent_handle,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryStrategy {
    // Claude-code format
    Default,
    // Amp threads format which includes logs from previous executions
    AmpResume,
}

/// Default context window for models (used until we get actual value from result)
const DEFAULT_CLAUDE_CONTEXT_WINDOW: u32 = 200_000;

/// Best-effort initial context window for a model, derived from its name.
///
/// This is only the placeholder shown until the CLI reports the real value in
/// the result message's `modelUsage` (see the `Result` handler), which always
/// wins. The heuristic just makes the pre-result display correct for models
/// whose window differs from the 200K default (otherwise the whole turn shows
/// 200K and only jumps to 1M once the final result arrives):
/// - Fable / Mythos ship a 1M context window *by default* (no opt-in variant).
/// - A `[1m]` suffix forces the 1M window explicitly (e.g. via an
///   `ANTHROPIC_DEFAULT_OPUS_MODEL='...[1m]'` pin; no longer in the picker).
/// - Current-generation Opus (4.7+, including Opus 5.x) and Sonnet 5 run at 1M
///   by default on the Anthropic API, and Opus is auto-upgraded to 1M on
///   Max/Team/Enterprise plans; the bare `opus`/`sonnet` aliases resolve to
///   these. A rare 200K deployment (Pro tier, an LLM gateway, or
///   `CLAUDE_CODE_DISABLE_1M_CONTEXT`) self-corrects downward from
///   `modelUsage`.
///
/// Older Opus (≤4.6) and everything else fall back to the 200K default and
/// self-correct once the first result arrives — new 1M models need no change.
fn initial_context_window_for_model(model: &str) -> u32 {
    let model = model.to_ascii_lowercase();
    const OPUS_1M_IDS: [&str; 3] = ["claude-opus-4-7", "claude-opus-4-8", "claude-opus-5"];
    let is_1m = model.contains("fable")
        || model.contains("mythos")
        || model.contains("[1m]")
        || model == "opus"
        || model == "sonnet"
        || model.contains("claude-sonnet-5")
        || OPUS_1M_IDS.iter().any(|id| model.contains(id));
    if is_1m {
        1_000_000
    } else {
        DEFAULT_CLAUDE_CONTEXT_WINDOW
    }
}

/// Flatten a background task's SDK transcript (the JSONL file reported by
/// `task_notification.output_file`) into display markdown for the shared
/// subagent transcript viewer. Unparseable lines are skipped, not fatal.
pub fn task_output_to_markdown(jsonl: &str) -> String {
    let mut sections: Vec<String> = Vec::new();
    for line in jsonl.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<ClaudeJson>(line) else {
            continue;
        };
        let (label, message) = match &event {
            ClaudeJson::User { message, .. } => ("User", message),
            ClaudeJson::Assistant { message, .. } => ("Agent", message),
            _ => continue,
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(text) = message.content.as_text().filter(|t| !t.trim().is_empty()) {
            parts.push(text.trim().to_string());
        }
        for item in message.content.items() {
            match item {
                ClaudeContentItem::Text { text } if !text.trim().is_empty() => {
                    parts.push(text.trim().to_string());
                }
                ClaudeContentItem::ToolUse { tool_data, .. } => {
                    parts.push(format!("_Tool:_ `{}`", tool_data.get_name()));
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            sections.push(format!("**{label}**\n\n{}", parts.join("\n\n")));
        }
    }
    if sections.is_empty() {
        plain_task_output(jsonl).unwrap_or_else(|| "_No transcript content._".to_string())
    } else {
        sections.join("\n\n")
    }
}

/// `local_bash` tasks spool raw shell output to their `output_file`, not SDK
/// JSONL. Surface that text verbatim (ANSI stripped, fenced) instead of
/// dropping every line as unparseable.
// ponytail: format sniffed as "no line is a Claude event"; key off the task
// type if the notification ever carries it.
fn plain_task_output(text: &str) -> Option<String> {
    let is_claude_event = |line: &str| {
        serde_json::from_str::<ClaudeJson>(line.trim())
            .is_ok_and(|event| !matches!(event, ClaudeJson::Unknown { .. }))
    };
    if text.lines().any(is_claude_event) {
        return None;
    }
    let text = strip_ansi_escapes::strip_str(text);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let longest_run = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    Some(format!("{fence}\n{text}\n{fence}"))
}

/// Normalize a background task transcript with the same entry model used by
/// the main conversation. Replacement patches update their original slot so
/// completed tool calls include their final status and output.
pub fn task_output_to_entries(jsonl: &str, worktree_path: &str) -> Vec<NormalizedEntry> {
    let mut processor = ClaudeLogProcessor::new_with_strategy(HistoryStrategy::Default);
    let entry_index = EntryIndexProvider::default();
    let mut entries = BTreeMap::new();

    for line in jsonl.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let Ok(event) = serde_json::from_str::<ClaudeJson>(line) else {
            continue;
        };

        let direct_user_text = if let ClaudeJson::User {
            message,
            is_synthetic,
            is_replay,
            ..
        } = &event
            && !is_synthetic
            && !is_replay
        {
            message
                .content
                .as_text()
                .map(|text| text.trim().to_string())
        } else {
            None
        };

        if let ClaudeJson::User {
            message,
            is_synthetic,
            is_replay,
            ..
        } = &event
            && !is_synthetic
            && !is_replay
        {
            let mut parts = direct_user_text
                .clone()
                .filter(|text| !text.is_empty())
                .into_iter()
                .collect::<Vec<_>>();
            parts.extend(message.content.items().filter_map(|item| match item {
                ClaudeContentItem::Text { text } if !text.trim().is_empty() => {
                    Some(text.trim().to_string())
                }
                _ => None,
            }));
            if !parts.is_empty() {
                entries.insert(
                    entry_index.next(),
                    NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::UserMessage,
                        content: parts.join("\n\n"),
                        metadata: None,
                    },
                );
            }
        }

        for patch in processor.normalize_entries(&event, worktree_path, &entry_index) {
            if let Some((index, entry)) = extract_normalized_entry_from_patch(&patch) {
                // The normalizer treats Claude's direct string user payload as
                // a system line; in a transcript it is the subagent's input.
                if direct_user_text.is_some()
                    && matches!(entry.entry_type, NormalizedEntryType::SystemMessage)
                {
                    continue;
                }
                entries.insert(index, entry);
            }
        }
    }

    if entries.is_empty()
        && let Some(content) = plain_task_output(jsonl)
    {
        return vec![NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::AssistantMessage,
            content,
            metadata: None,
        }];
    }
    entries.into_values().collect()
}

pub fn claude_projects_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".claude/projects"))
}

/// Internal stdout marker the Stop hook callback uses to forward agent-scheduled
/// wakeups (session_crons) to the log storage consumer. The JSON array of crons
/// follows the prefix on the same line. Not part of the Claude CLI protocol.
pub(crate) const SCHEDULED_WAKEUP_MARKER: &str = "__VK_SCHEDULED_WAKEUP__";

/// Internal stdout marker the Stop hook callback uses to surface that the turn
/// is being held open while `run_in_background` task(s) finish. A JSON array of
/// task command/description strings follows the prefix on the same line. Not
/// part of the Claude CLI protocol.
pub(crate) const BACKGROUND_WAIT_MARKER: &str = "__VK_BACKGROUND_WAIT__";

/// Handles log processing and interpretation for Claude executor
pub struct ClaudeLogProcessor {
    model_name: Option<String>,
    // Map tool_use_id -> structured info for follow-up ToolResult replacement
    tool_map: HashMap<String, ClaudeToolCallInfo>,
    // Map tool_use_id -> live subagent activity (latest `task_progress` line and
    // elapsed ms) so later task events keep showing it.
    task_meta: HashMap<String, ClaudeTaskMeta>,
    // Strategy controlling how to handle history and user messages
    strategy: HistoryStrategy,
    streaming_messages: HashMap<String, StreamingMessageState>,
    streaming_message_id: Option<String>,
    last_assistant_message: Option<String>,
    // Main model name (excluding subagents). Only used internally for context window tracking.
    main_model_name: Option<String>,
    main_model_context_window: u32,
    context_tokens_used: u32,
    // Set once a rate-limit rejection has been surfaced this process so the
    // Result-error fallback doesn't emit a second (time-less) entry on top of the
    // structured `rate_limit_event` one.
    rate_limit_reported: bool,
    /// Live `BackgroundTasksWaiting` notices as `(entry index, tasks left)`. The
    /// notice renders a spinner to explain an ongoing wait, so it has to be
    /// settled once the awaited tasks end — otherwise it spins forever in a
    /// finished conversation. The agent is idle while it waits, so every
    /// `task_notification` during the wait is one of the tasks being awaited.
    background_waits: Vec<(usize, usize)>,
}

impl ClaudeLogProcessor {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_strategy(HistoryStrategy::Default)
    }

    fn new_with_strategy(strategy: HistoryStrategy) -> Self {
        Self {
            model_name: None,
            main_model_name: None,
            tool_map: HashMap::new(),
            task_meta: HashMap::new(),
            strategy,
            streaming_messages: HashMap::new(),
            streaming_message_id: None,
            last_assistant_message: None,
            main_model_context_window: DEFAULT_CLAUDE_CONTEXT_WINDOW,
            context_tokens_used: 0,
            rate_limit_reported: false,
            background_waits: Vec::new(),
        }
    }

    /// One awaited background task reported its end: drop it from every live
    /// wait notice and replace the notice once nothing is left to wait for.
    fn settle_background_waits(&mut self) -> Vec<json_patch::Patch> {
        let mut patches = Vec::new();
        self.background_waits.retain_mut(|(index, remaining)| {
            *remaining = remaining.saturating_sub(1);
            if *remaining > 0 {
                return true;
            }
            patches.push(ConversationPatch::replace(
                *index,
                NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::SystemMessage,
                    content: "Background tasks finished".to_string(),
                    metadata: None,
                },
            ));
            false
        });
        patches
    }

    /// Process raw logs and convert them to normalized entries with patches
    pub fn process_logs(
        msg_store: Arc<MsgStore>,
        current_dir: &Path,
        entry_index_provider: EntryIndexProvider,
        strategy: HistoryStrategy,
    ) -> tokio::task::JoinHandle<()> {
        let current_dir_clone = current_dir.to_owned();
        tokio::spawn(async move {
            let mut stream = msg_store.history_plus_stream();
            // Token deltas re-send the whole streamed entry; hold those per
            // entry and let every other message flush what is pending.
            let msg_store = ThrottledMsgStore::new(msg_store);
            let mut buffer = String::new();
            let worktree_path = current_dir_clone.to_string_lossy().to_string();
            let mut session_id_extracted = false;
            let mut processor = Self::new_with_strategy(strategy);
            // Track pending assistant UUID - only committed when we see a Result message
            let mut pending_assistant_uuid: Option<String> = None;

            while let Some(item) = stream.next().await {
                let msg = match item {
                    Ok(msg) => msg,
                    // A span the store could not replay from history: the
                    // buffer now holds the head of a line whose tail is gone.
                    // Drop it and keep normalizing — ending the loop would
                    // freeze the conversation for the rest of the turn.
                    Err(error) => {
                        tracing::error!(
                            %error,
                            "Claude log stream lost messages; resuming normalization"
                        );
                        buffer.clear();
                        continue;
                    }
                };
                let chunk = match msg {
                    LogMsg::Stdout(x) => x,
                    LogMsg::JsonPatch(_)
                    | LogMsg::SessionId(_)
                    | LogMsg::MessageId(_)
                    | LogMsg::ScheduledResume(_)
                    | LogMsg::Stderr(_)
                    | LogMsg::Ready => continue,
                    LogMsg::Finished | LogMsg::StorageFinished => break,
                };

                buffer.push_str(&chunk);

                // Process complete JSON lines
                for line in buffer
                    .split_inclusive('\n')
                    .filter(|l| l.ends_with('\n'))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    // Filter out claude-code-router service messages
                    if trimmed.starts_with("Service not running, starting service")
                        || trimmed
                            .contains("claude code router service has been successfully stopped")
                    {
                        continue;
                    }

                    // Intercept the internal scheduled-wakeup marker emitted by
                    // the Stop hook callback; forward it to storage as a
                    // ScheduledResume instead of rendering it as agent output.
                    if let Some(crons_json) = trimmed.strip_prefix(SCHEDULED_WAKEUP_MARKER) {
                        msg_store.push_scheduled_resume(crons_json.to_string());
                        continue;
                    }

                    // Intercept the internal background-wait marker emitted by the
                    // Stop hook callback; render it inline as a
                    // BackgroundTasksWaiting entry so the user sees the agent is
                    // waiting on its background task(s), not just spinning.
                    if let Some(tasks_json) = trimmed.strip_prefix(BACKGROUND_WAIT_MARKER) {
                        let tasks: Vec<String> =
                            serde_json::from_str(tasks_json).unwrap_or_default();
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::BackgroundTasksWaiting {
                                tasks: tasks.clone(),
                            },
                            content: if tasks.is_empty() {
                                "Waiting for a background task to finish".to_string()
                            } else {
                                format!("Waiting for {} background task(s) to finish", tasks.len())
                            },
                            metadata: None,
                        };
                        let patch_id = entry_index_provider.next();
                        // `tasks` can arrive empty (older payloads); still expect
                        // one notification so the notice can clear itself.
                        processor
                            .background_waits
                            .push((patch_id, tasks.len().max(1)));
                        msg_store
                            .push_patch(ConversationPatch::add_normalized_entry(patch_id, entry));
                        continue;
                    }

                    // The CLI multiplexes subagent output onto this stream. Filter
                    // before tracking session/message IDs or mutating stream state;
                    // task_output_to_entries still reads the child's own transcript.
                    let json = serde_json::from_str::<serde_json::Value>(trimmed);
                    if json
                        .as_ref()
                        .ok()
                        .and_then(|json| json.get("parent_tool_use_id"))
                        .is_some_and(serde_json::Value::is_string)
                    {
                        continue;
                    }
                    match json.and_then(serde_json::from_value::<ClaudeJson>) {
                        Ok(claude_json) => {
                            if !session_id_extracted
                                && let Some(session_id) = Self::extract_session_id(&claude_json)
                            {
                                msg_store.push_session_id(session_id);
                                session_id_extracted = true;
                            }

                            // Track message UUIDs for --resume-session-at:
                            // - User messages: always valid, push immediately and clear pending
                            // - Assistant messages: may have incomplete tool calls, store as pending
                            // - Result messages: confirms assistant turn is complete, commit pending
                            match &claude_json {
                                ClaudeJson::User { uuid, .. } => {
                                    pending_assistant_uuid = None;
                                    if let Some(uuid) = uuid {
                                        msg_store.push_message_id(uuid.clone());
                                    }
                                }
                                ClaudeJson::Assistant { uuid, .. } => {
                                    pending_assistant_uuid = uuid.clone();
                                }
                                ClaudeJson::Result { .. } => {
                                    if let Some(uuid) = pending_assistant_uuid.take() {
                                        msg_store.push_message_id(uuid);
                                    }
                                }
                                _ => {}
                            }

                            let patches = processor.normalize_entries(
                                &claude_json,
                                &worktree_path,
                                &entry_index_provider,
                            );
                            let streaming_delta = matches!(
                                claude_json,
                                ClaudeJson::StreamEvent {
                                    event: ClaudeStreamEvent::ContentBlockDelta { .. },
                                    ..
                                }
                            );
                            if !streaming_delta {
                                msg_store.flush();
                            }
                            for patch in patches {
                                if streaming_delta {
                                    msg_store.push_patch_deferred(patch);
                                } else {
                                    msg_store.push_patch(patch);
                                }
                            }
                        }
                        Err(_) => {
                            // Handle non-JSON output as raw system message
                            if !trimmed.is_empty() {
                                let entry = NormalizedEntry {
                                    timestamp: None,
                                    entry_type: NormalizedEntryType::SystemMessage,
                                    content: trimmed.to_string(),
                                    metadata: None,
                                };

                                let patch_id = entry_index_provider.next();
                                let patch =
                                    ConversationPatch::add_normalized_entry(patch_id, entry);
                                msg_store.push_patch(patch);
                            }
                        }
                    }
                }

                // Keep the partial line in the buffer
                buffer = buffer.rsplit('\n').next().unwrap_or("").to_owned();
            }

            // Handle any remaining content in buffer
            if !buffer.trim().is_empty() {
                let entry = NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::SystemMessage,
                    content: buffer.trim().to_string(),
                    metadata: None,
                };

                let patch_id = entry_index_provider.next();
                let patch = ConversationPatch::add_normalized_entry(patch_id, entry);
                msg_store.push_patch(patch);
            }
        })
    }

    /// Extract session ID from Claude JSON
    fn extract_session_id(claude_json: &ClaudeJson) -> Option<String> {
        match claude_json {
            ClaudeJson::System { .. } => None, // session might not have been initialized yet
            ClaudeJson::Assistant { session_id, .. } => session_id.clone(),
            ClaudeJson::User { session_id, .. } => session_id.clone(),
            ClaudeJson::ToolUse { session_id, .. } => session_id.clone(),
            ClaudeJson::ToolResult { session_id, .. } => session_id.clone(),
            ClaudeJson::Result { session_id, .. } => session_id.clone(),
            ClaudeJson::StreamEvent { .. } => None, // session might not have been initialized yet
            ClaudeJson::ApprovalRequested { .. } => None,
            ClaudeJson::ApprovalResponse { .. } => None,
            ClaudeJson::QuestionResponse { .. } => None,
            ClaudeJson::ControlRequest { .. } => None,
            ClaudeJson::ControlResponse { .. } => None,
            ClaudeJson::ControlCancelRequest { .. } => None,
            ClaudeJson::RateLimitEvent { session_id, .. } => session_id.clone(),
            ClaudeJson::ToolProgress { .. } => None,
            ClaudeJson::Unknown { .. } => None,
        }
    }

    /// Generate warning entry if API key source is ANTHROPIC_API_KEY
    fn warn_if_unmanaged_key(src: &Option<String>) -> Option<NormalizedEntry> {
        match src.as_deref() {
            Some("ANTHROPIC_API_KEY") => {
                tracing::warn!(
                    "ANTHROPIC_API_KEY env variable detected, your Anthropic subscription is not being used"
                );
                Some(NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::ErrorMessage { error_type: NormalizedEntryError::Other,
                    },
                    content: "Claude Code + ANTHROPIC_API_KEY detected. Usage will be billed via Anthropic pay-as-you-go instead of your Claude subscription. If this is unintended, please select the `disable_api_key` checkbox in the conding-agent-configurations settings page.".to_string(),
                    metadata: None,
                })
            }
            _ => None,
        }
    }

    /// Normalize Claude tool_result content to either Markdown string or parsed JSON.
    /// - If content is a string that parses as JSON, return Json with parsed value.
    /// - If content is a string (non-JSON), return Markdown with the raw string.
    /// - If content is an array of { text: string }, join texts as Markdown.
    /// - Otherwise return Json with the original value.
    fn normalize_claude_tool_result_value(
        content: &serde_json::Value,
    ) -> (crate::logs::ToolResultValueType, serde_json::Value) {
        if let Some(s) = content.as_str() {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                return (crate::logs::ToolResultValueType::Json, parsed);
            }
            return (
                crate::logs::ToolResultValueType::Markdown,
                serde_json::Value::String(s.to_string()),
            );
        }

        if let Ok(items) = serde_json::from_value::<Vec<ClaudeToolResultTextItem>>(content.clone())
            && !items.is_empty()
        {
            let joined = items
                .into_iter()
                .map(|i| i.text)
                .collect::<Vec<_>>()
                .join("\n\n");
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&joined) {
                return (crate::logs::ToolResultValueType::Json, parsed);
            }
            return (
                crate::logs::ToolResultValueType::Markdown,
                serde_json::Value::String(joined),
            );
        }

        (crate::logs::ToolResultValueType::Json, content.clone())
    }

    fn build_tool_use_entry(
        tool_data: &ClaudeToolData,
        worktree_path: &str,
        status: ToolStatus,
    ) -> (NormalizedEntry, String, String) {
        let tool_name = tool_data.get_name().to_string();
        let action_type = Self::extract_action_type(tool_data, worktree_path);
        let content = Self::generate_concise_content(tool_data, &action_type, worktree_path);
        let entry = Self::tool_use_entry(tool_name.clone(), action_type, status, content.clone());
        (entry, tool_name, content)
    }

    /// (subagent_type, original description) of a tracked Task tool call.
    /// The original description keeps task event replacements from adopting
    /// the entry's display content (`Task: \`…\``) as the panel title.
    fn task_tool_fields(info: &ClaudeToolCallInfo) -> (Option<String>, Option<String>) {
        if let ClaudeToolData::Task {
            subagent_type,
            description,
            ..
        } = &info.tool_data
        {
            (subagent_type.clone(), description.clone())
        } else {
            (None, None)
        }
    }

    fn tool_use_entry(
        tool_name: String,
        action_type: ActionType,
        status: ToolStatus,
        content: String,
    ) -> NormalizedEntry {
        NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::ToolUse {
                tool_name,
                action_type,
                status,
            },
            content,
            metadata: None,
        }
    }

    fn replace_tool_entry_status(
        &mut self,
        tool_call_id: &str,
        status: ToolStatus,
        worktree_path: &str,
        patches: &mut Vec<json_patch::Patch>,
    ) {
        if let Some(info) = self.tool_map.get(tool_call_id).cloned() {
            let action_type = Self::extract_action_type(&info.tool_data, worktree_path);
            let entry = Self::tool_use_entry(
                info.tool_name.clone(),
                action_type,
                status,
                info.content.clone(),
            );
            patches.push(ConversationPatch::replace(info.entry_index, entry));
        }
    }

    /// Convert Claude content item to normalized entry
    fn content_item_to_normalized_entry(
        content_item: &ClaudeContentItem,
        role: &str,
        worktree_path: &str,
        last_assistant_message: &mut Option<String>,
    ) -> Option<NormalizedEntry> {
        match content_item {
            ClaudeContentItem::Text { text } => {
                let entry_type = match role {
                    "assistant" => NormalizedEntryType::AssistantMessage,
                    _ => return None,
                };
                *last_assistant_message = Some(text.clone());
                // No metadata: it only ever mirrored `content`, doubling every
                // streamed replace of the entry.
                Some(NormalizedEntry {
                    timestamp: None,
                    entry_type,
                    content: text.clone(),
                    metadata: None,
                })
            }
            ClaudeContentItem::Thinking { thinking } => Some(NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::Thinking,
                content: thinking.clone(),
                metadata: None,
            }),
            ClaudeContentItem::ToolUse { tool_data, id: _ } => {
                let (entry, _, _) =
                    Self::build_tool_use_entry(tool_data, worktree_path, ToolStatus::Created);
                Some(entry)
            }
            ClaudeContentItem::ToolResult { .. } => {
                // TODO: Add proper ToolResult support to NormalizedEntry when the type system supports it
                None
            }
            ClaudeContentItem::Unknown => None,
        }
    }

    /// Extract action type from structured tool data
    fn extract_action_type(tool_data: &ClaudeToolData, worktree_path: &str) -> ActionType {
        match tool_data {
            ClaudeToolData::Read { file_path } => {
                let path = make_path_relative(file_path, worktree_path);
                if images::is_image_path(&path) {
                    ActionType::ImageView { path }
                } else {
                    ActionType::FileRead { path }
                }
            }
            ClaudeToolData::Edit {
                file_path,
                old_string,
                new_string,
            } => {
                let changes = if old_string.is_some() || new_string.is_some() {
                    vec![FileChange::Edit {
                        unified_diff: create_unified_diff(
                            file_path,
                            &old_string.clone().unwrap_or_default(),
                            &new_string.clone().unwrap_or_default(),
                        ),
                        has_line_numbers: false,
                    }]
                } else {
                    vec![]
                };
                ActionType::FileEdit {
                    path: make_path_relative(file_path, worktree_path),
                    changes,
                }
            }
            ClaudeToolData::MultiEdit { file_path, edits } => {
                let changes: Vec<FileChange> = edits
                    .iter()
                    .filter(|edit| edit.old_string.is_some() || edit.new_string.is_some())
                    .map(|edit| FileChange::Edit {
                        unified_diff: create_unified_diff(
                            file_path,
                            &edit.old_string.clone().unwrap_or_default(),
                            &edit.new_string.clone().unwrap_or_default(),
                        ),
                        has_line_numbers: false,
                    })
                    .collect();
                ActionType::FileEdit {
                    path: make_path_relative(file_path, worktree_path),
                    changes,
                }
            }
            ClaudeToolData::Write { file_path, content } => {
                let diffs = vec![FileChange::Write {
                    content: content.clone(),
                }];
                ActionType::FileEdit {
                    path: make_path_relative(file_path, worktree_path),
                    changes: diffs,
                }
            }
            ClaudeToolData::Bash { command, .. } => ActionType::CommandRun {
                command: command.clone(),
                result: None,
                category: CommandCategory::from_command(command),
            },
            ClaudeToolData::Grep { pattern, .. } => ActionType::Search {
                query: pattern.clone(),
            },
            ClaudeToolData::WebFetch { url, .. } => ActionType::WebFetch { url: url.clone() },
            ClaudeToolData::WebSearch { query, .. } => ActionType::WebFetch { url: query.clone() },
            ClaudeToolData::Task {
                description,
                prompt,
                subagent_type,
            } => {
                let task_description = if let Some(desc) = description {
                    desc.clone()
                } else {
                    prompt.clone().unwrap_or_default()
                };
                ActionType::TaskCreate {
                    description: task_description,
                    subagent_type: subagent_type.clone(),
                    result: None,
                    last_activity: None,
                    duration_ms: None,
                    // Foreground subagents have no individually controllable
                    // handle; background tasks gain one via `task_started`.
                    control: None,
                }
            }
            ClaudeToolData::ExitPlanMode { plan } => {
                ActionType::PlanPresentation { plan: plan.clone() }
            }
            ClaudeToolData::NotebookEdit { .. } => ActionType::Tool {
                tool_name: "NotebookEdit".to_string(),
                arguments: Some(serde_json::to_value(tool_data).unwrap_or(serde_json::Value::Null)),
                result: None,
            },
            ClaudeToolData::TodoWrite { todos } => ActionType::TodoManagement {
                todos: todos
                    .iter()
                    .map(|t| TodoItem {
                        content: t.content.clone(),
                        status: t.status.clone(),
                        priority: t.priority.clone(),
                    })
                    .collect(),
                operation: "write".to_string(),
            },
            ClaudeToolData::TodoRead { .. } => ActionType::TodoManagement {
                todos: vec![],
                operation: "read".to_string(),
            },
            ClaudeToolData::Glob { pattern, .. } => ActionType::Search {
                query: pattern.clone(),
            },
            ClaudeToolData::LS { .. } => ActionType::Other {
                description: "List directory".to_string(),
            },
            ClaudeToolData::Oracle { .. } => ActionType::Other {
                description: "Oracle".to_string(),
            },
            ClaudeToolData::Mermaid { .. } => ActionType::Other {
                description: "Mermaid diagram".to_string(),
            },
            ClaudeToolData::CodebaseSearchAgent { .. } => ActionType::Other {
                description: "Codebase search".to_string(),
            },
            ClaudeToolData::UndoEdit { .. } => ActionType::Other {
                description: "Undo edit".to_string(),
            },
            ClaudeToolData::AskUserQuestion { questions } => ActionType::AskUserQuestion {
                questions: questions
                    .iter()
                    .map(|q| AskUserQuestionItem {
                        question: q.question.clone(),
                        header: q.header.clone(),
                        options: q
                            .options
                            .iter()
                            .map(|o| AskUserQuestionOption {
                                label: o.label.clone(),
                                description: o.description.clone(),
                            })
                            .collect(),
                        multi_select: q.multi_select,
                        allow_custom_answer: None,
                    })
                    .collect(),
            },
            ClaudeToolData::Unknown { .. } => {
                // Surface MCP tools as generic Tool with args
                let name = tool_data.get_name();
                if name.starts_with("mcp__") {
                    let parts: Vec<&str> = name.split("__").collect();
                    let label = if parts.len() >= 3 {
                        format!("mcp:{}:{}", parts[1], parts[2])
                    } else {
                        name.to_string()
                    };
                    // Extract `input` if present by serializing then deserializing to a tiny struct
                    let args = serde_json::to_value(tool_data)
                        .ok()
                        .and_then(|v| serde_json::from_value::<ClaudeToolWithInput>(v).ok())
                        .map(|w| w.input)
                        .unwrap_or(serde_json::Value::Null);
                    ActionType::Tool {
                        tool_name: label,
                        arguments: Some(args),
                        result: None,
                    }
                } else {
                    ActionType::Other {
                        description: format!("Tool: {}", tool_data.get_name()),
                    }
                }
            }
        }
    }

    /// Build a `RateLimitInfo` entry from a `rate_limit_event`'s
    /// `rate_limit_info` payload, but only when `status == "rejected"` (the
    /// request was actually blocked). Informational "allowed" updates return
    /// `None` so they don't trigger auto-resume.
    fn rate_limit_entry_from_event(info: Option<&serde_json::Value>) -> Option<NormalizedEntry> {
        let info = info?;
        // `status` is the authoritative per-request outcome ("allowed" /
        // "rejected"). `overageStatus` describes whether overage billing is
        // permitted on the account and can be a static attribute, so it must
        // not, on its own, be read as a limit hit — a genuine rejection always
        // sets `status`, so gating on it cannot miss a real block while
        // avoiding false positives on routine usage updates.
        let status = info.get("status").and_then(|v| v.as_str());
        if status != Some("rejected") {
            return None;
        }
        // Accept either camelCase (`resetsAt`) or snake_case (`resets_at`); the
        // exact casing the CLI emits has varied, and losing it silently downgrades
        // an exact resume to the conservative multi-hour fallback.
        let resets_at = ["resetsAt", "resets_at"]
            .iter()
            .find_map(|k| info.get(*k))
            .and_then(Self::parse_reset_timestamp);
        let scope = ["rateLimitType", "rate_limit_type"]
            .iter()
            .find_map(|k| info.get(*k))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Some(NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::RateLimitInfo(crate::logs::RateLimitInfo {
                limit_reached: true,
                resets_at,
                scope,
            }),
            content: "Usage rate limit reached".to_string(),
            metadata: None,
        })
    }

    /// Parse a rate-limit reset time that may arrive as an epoch (seconds or
    /// milliseconds) or an RFC3339 string, normalizing to RFC3339.
    fn parse_reset_timestamp(v: &serde_json::Value) -> Option<String> {
        // Values past ~year 5138 in seconds are actually milliseconds.
        let from_epoch = |n: i64| {
            let secs = if n > 100_000_000_000 { n / 1000 } else { n };
            chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339())
        };
        if let Some(n) = v.as_i64() {
            return from_epoch(n);
        }
        if let Some(f) = v.as_f64() {
            return from_epoch(f as i64);
        }
        if let Some(s) = v.as_str() {
            if chrono::DateTime::parse_from_rfc3339(s).is_ok() {
                return Some(s.to_string());
            }
            if let Ok(n) = s.parse::<i64>() {
                return from_epoch(n);
            }
        }
        None
    }

    /// Convert Claude JSON to normalized patches
    fn normalize_entries(
        &mut self,
        claude_json: &ClaudeJson,
        worktree_path: &str,
        entry_index_provider: &EntryIndexProvider,
    ) -> Vec<json_patch::Patch> {
        let mut patches = Vec::new();
        match claude_json {
            ClaudeJson::System {
                subtype,
                api_key_source,
                model,
                status,
                tool_use_id,
                description,
                task_type,
                subagent_type,
                prompt,
                summary,
                usage,
                task_id,
                output_file,
                ..
            } => {
                // emit billing warning if required
                if let Some(warning) = Self::warn_if_unmanaged_key(api_key_source) {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, warning));
                }

                // keep the existing behaviour for the normal system message
                match subtype.as_deref() {
                    Some("init") => {
                        if self.main_model_name.is_none() {
                            // this name matches the model names in the usage report in the result message
                            if let Some(model) = model {
                                self.main_model_name = Some(model.clone());
                                self.main_model_context_window =
                                    initial_context_window_for_model(model);
                            }
                        }
                        // Skip system init messages because it doesn't contain the actual model that will be used in assistant messages in case of claude-code-router.
                        // We'll send system initialized message with first assistant message that has a model field.
                    }
                    Some("status") => {
                        if let Some(status) = status
                            && status != "requesting"
                        {
                            patches.push(add_system_message(status.clone(), entry_index_provider));
                        }
                    }
                    Some("compact_boundary") => {
                        patches.push(add_system_message(
                            "Context compacted".to_string(),
                            entry_index_provider,
                        ));
                    }
                    // Progress-only signal emitted during redacted/extended
                    // thinking. The estimate is already surfaced in the live
                    // thinking entry (via thinking deltas), so skip it here to
                    // avoid stacking a new "System: thinking_tokens" row per event.
                    Some("thinking_tokens") => {}
                    Some(
                        "hook_started"
                        | "hook_progress"
                        | "hook_response"
                        | "background_tasks_changed"
                        | "task_updated"
                        | "notification",
                    ) => {}
                    Some("task_started") => {
                        if let Some(tool_use_id) = tool_use_id {
                            // Only `task_started` (the background-task registry
                            // event) carries a stoppable task id; foreground
                            // subagents never emit it.
                            let meta = self.task_meta.entry(tool_use_id.clone()).or_default();
                            meta.task_id = task_id.clone();
                            meta.has_live_transcript = task_type.as_deref() != Some("local_bash");
                            let control = meta.control();
                            if !self.tool_map.contains_key(tool_use_id) {
                                let desc =
                                    description.clone().unwrap_or_else(|| "Task".to_string());
                                // Prefer the specific agent role over the generic
                                // task kind (`local_agent` / `local_bash`).
                                let role = subagent_type.clone().or_else(|| task_type.clone());
                                let entry = Self::tool_use_entry(
                                    "Task".to_string(),
                                    ActionType::TaskCreate {
                                        description: desc.clone(),
                                        subagent_type: role.clone(),
                                        result: None,
                                        last_activity: None,
                                        duration_ms: None,
                                        control,
                                    },
                                    ToolStatus::Created,
                                    desc.clone(),
                                );
                                let idx = entry_index_provider.next();
                                patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                                self.tool_map.insert(
                                    tool_use_id.clone(),
                                    ClaudeToolCallInfo {
                                        entry_index: idx,
                                        tool_name: "Task".to_string(),
                                        tool_data: ClaudeToolData::Task {
                                            subagent_type: role,
                                            description: description.clone(),
                                            prompt: prompt.clone(),
                                        },
                                        content: desc,
                                    },
                                );
                            }
                        }
                    }
                    Some("task_progress") => {
                        if let (Some(tool_use_id), Some(desc)) = (tool_use_id, description)
                            && let Some(info) = self.tool_map.get_mut(tool_use_id)
                            // The CLI runs plain tool calls (background Bash,
                            // Monitor) through the same task machinery as
                            // subagents. Rewriting those entries as TaskCreate
                            // would show a shell command as a subagent card and
                            // lose the command text, so only real Task tools
                            // become subagent entries.
                            && matches!(info.tool_data, ClaudeToolData::Task { .. })
                        {
                            // `task_progress` names the specific subagent role;
                            // upgrade entries that only had a generic kind.
                            if let ClaudeToolData::Task {
                                subagent_type: stored,
                                ..
                            } = &mut info.tool_data
                                && subagent_type.is_some()
                            {
                                *stored = subagent_type.clone();
                            }
                            let info = info.clone();
                            let meta = self.task_meta.entry(tool_use_id.clone()).or_default();
                            meta.last_activity = Some(desc.clone());
                            if let Some(ms) = usage
                                .as_ref()
                                .and_then(|u| u.get("duration_ms"))
                                .and_then(|v| v.as_u64())
                            {
                                meta.duration_ms = u32::try_from(ms).ok();
                            }
                            let meta = meta.clone();
                            let (subagent_type, task_desc) = Self::task_tool_fields(&info);
                            let entry = Self::tool_use_entry(
                                info.tool_name.clone(),
                                ActionType::TaskCreate {
                                    description: task_desc.unwrap_or_else(|| info.content.clone()),
                                    subagent_type,
                                    result: None,
                                    last_activity: meta.last_activity.clone(),
                                    duration_ms: meta.duration_ms,
                                    control: meta.control(),
                                },
                                ToolStatus::Created,
                                desc.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        }
                    }
                    Some("task_notification") => {
                        // Terminal for its task whatever the tool was, so it
                        // also counts down the wait notice of a held turn —
                        // including tools whose entry is left alone below.
                        patches.extend(self.settle_background_waits());
                        if let Some(tool_use_id) = tool_use_id
                            && let Some(info) = self.tool_map.get(tool_use_id).cloned()
                            // Subagent cards are for Task tools; a command keeps
                            // its command row and only takes the status (see
                            // below). Anything else the CLI wraps in a task
                            // keeps whatever its own tool_result rendered.
                            && matches!(
                                info.tool_data,
                                ClaudeToolData::Task { .. } | ClaudeToolData::Bash { .. }
                            )
                        {
                            // "stopped" = interrupted before finishing; showing it
                            // as success would misreport cancelled subagents.
                            let task_status = match status.as_deref() {
                                Some("failed") | Some("error") | Some("stopped") => {
                                    ToolStatus::Failed
                                }
                                _ => ToolStatus::Success,
                            };
                            // A backgrounded command settles here (its
                            // tool_result was only the launch ack), but it stays
                            // a command row: same command, same output, only the
                            // status moves to the task's terminal state.
                            if let ClaudeToolData::Bash { .. } = info.tool_data {
                                let result = self
                                    .task_meta
                                    .get(tool_use_id)
                                    .and_then(|meta| meta.command_result.clone());
                                let entry = Self::tool_use_entry(
                                    info.tool_name.clone(),
                                    ActionType::CommandRun {
                                        command: info.content.clone(),
                                        result,
                                        category: CommandCategory::from_command(&info.content),
                                    },
                                    task_status,
                                    info.content.clone(),
                                );
                                patches.push(ConversationPatch::replace(info.entry_index, entry));
                            } else {
                                let (subagent_type, task_desc) = Self::task_tool_fields(&info);
                                let meta = self.task_meta.entry(tool_use_id.clone()).or_default();
                                meta.finished = true;
                                // Terminal entries never show a stop button, so
                                // accepting the notification's task id (e.g. when a
                                // replay missed `task_started`) can't mislabel a
                                // foreground subagent as stoppable.
                                if meta.task_id.is_none() {
                                    meta.task_id = task_id.clone();
                                }
                                if let Some(path) =
                                    output_file.clone().filter(|path| !path.is_empty())
                                {
                                    meta.output_file = Some(path);
                                }
                                let meta = meta.clone();
                                let desc = summary
                                    .clone()
                                    .or(description.clone())
                                    .or(task_desc)
                                    .unwrap_or_else(|| info.content.clone());
                                let entry = Self::tool_use_entry(
                                    info.tool_name.clone(),
                                    ActionType::TaskCreate {
                                        description: desc.clone(),
                                        subagent_type,
                                        result: None,
                                        last_activity: meta.last_activity.clone(),
                                        duration_ms: meta.duration_ms,
                                        control: meta.control(),
                                    },
                                    task_status,
                                    desc,
                                );
                                patches.push(ConversationPatch::replace(info.entry_index, entry));
                            }
                        }
                    }
                    Some(subtype) => {
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::SystemMessage,
                            content: format!("System: {subtype}"),
                            metadata: Some(
                                serde_json::to_value(claude_json)
                                    .unwrap_or(serde_json::Value::Null),
                            ),
                        };
                        let idx = entry_index_provider.next();
                        patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                    }
                    None => {
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::SystemMessage,
                            content: "System message".to_string(),
                            metadata: Some(
                                serde_json::to_value(claude_json)
                                    .unwrap_or(serde_json::Value::Null),
                            ),
                        };
                        let idx = entry_index_provider.next();
                        patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                    }
                }
            }
            ClaudeJson::Assistant {
                message, timestamp, ..
            } => {
                if let Some(patch) = extract_model_name(self, message, entry_index_provider) {
                    patches.push(patch);
                }

                // Claude Code sends one `assistant` event per finished content
                // block (same message id): `[thinking]`, then `[text]`. The
                // streamed state is therefore consumed block by block and only
                // dropped once the message stopped streaming and every streamed
                // entry was matched; dropping it on the first event discarded
                // every later text delta, so the reply appeared all at once.
                let state_key = message
                    .id
                    .clone()
                    .filter(|id| self.streaming_messages.contains_key(id))
                    .or_else(|| {
                        // The final `assistant` id didn't match any streamed
                        // `message_start` id (or the message carries no id at all).
                        // Claude streams one message at a time, so when exactly ONE
                        // streamed message still has unmatched entries it must be
                        // this one — reuse it instead of orphaning the streamed entry
                        // (which would render the whole response twice). Stay
                        // conservative: with 0 or 2+ pending states we can't safely
                        // guess, so fall through and let a fresh entry be allocated.
                        let mut pending = self
                            .streaming_messages
                            .iter()
                            .filter(|(_, state)| !state.fully_consumed())
                            .map(|(key, _)| key);
                        match (pending.next(), pending.next()) {
                            (Some(key), None) => Some(key.clone()),
                            _ => None,
                        }
                    });

                // Reuse the entry indices allocated while streaming so the final
                // non-partial `assistant` message REPLACES what was already rendered
                // instead of duplicating it. Match streamed blocks to final content
                // items by KIND in stream order, NOT by absolute position: the final
                // message may omit streamed blocks (e.g. extended-thinking turns drop
                // the `thinking` block), which shifts positional indices and would make
                // the visible text reuse the thinking entry while its own streamed entry
                // is left behind -> the whole response renders twice.
                let (mut text_indices, mut thinking_indices) = state_key
                    .as_ref()
                    .and_then(|key| self.streaming_messages.get(key))
                    .map(|state| state.entry_indices_by_kind())
                    .unwrap_or_default();
                let mut consumed = Vec::new();

                for item in message.content.items() {
                    match item {
                        ClaudeContentItem::ToolUse { id, tool_data } => {
                            let (mut entry, tool_name, content_text) = Self::build_tool_use_entry(
                                tool_data,
                                worktree_path,
                                ToolStatus::Created,
                            );
                            // The final assistant message can re-emit a Task
                            // tool_use after `task_progress` events already ran;
                            // re-attach the live activity so the replace doesn't
                            // blank it until the next progress event.
                            if let Some(meta) = self.task_meta.get(id)
                                && let NormalizedEntryType::ToolUse {
                                    action_type:
                                        ActionType::TaskCreate {
                                            last_activity,
                                            duration_ms,
                                            control,
                                            ..
                                        },
                                    ..
                                } = &mut entry.entry_type
                            {
                                *last_activity = meta.last_activity.clone();
                                *duration_ms = meta.duration_ms;
                                *control = meta.control();
                            }
                            // Tool calls are tracked via `tool_map`, never the streaming
                            // `contents` map (which only holds text/thinking), so reuse
                            // the index from there.
                            let existing_idx = self.tool_map.get(id).map(|info| info.entry_index);
                            let is_new = existing_idx.is_none();
                            let id_num =
                                existing_idx.unwrap_or_else(|| entry_index_provider.next());
                            self.tool_map.insert(
                                id.clone(),
                                ClaudeToolCallInfo {
                                    entry_index: id_num,
                                    tool_name: tool_name.clone(),
                                    tool_data: tool_data.clone(),
                                    content: content_text,
                                },
                            );
                            let patch = if is_new {
                                ConversationPatch::add_normalized_entry(id_num, entry)
                            } else {
                                ConversationPatch::replace(id_num, entry)
                            };
                            patches.push(patch);
                        }
                        ClaudeContentItem::Text { .. } | ClaudeContentItem::Thinking { .. } => {
                            if let Some(mut entry) = Self::content_item_to_normalized_entry(
                                item,
                                &message.role,
                                worktree_path,
                                &mut self.last_assistant_message,
                            ) {
                                entry.timestamp = timestamp.clone();
                                let reused = match item {
                                    ClaudeContentItem::Thinking { .. } => {
                                        thinking_indices.pop_front()
                                    }
                                    _ => text_indices.pop_front(),
                                };
                                let is_new = reused.is_none();
                                consumed.extend(reused);
                                let idx = reused.unwrap_or_else(|| entry_index_provider.next());
                                let patch = if is_new {
                                    ConversationPatch::add_normalized_entry(idx, entry)
                                } else {
                                    ConversationPatch::replace(idx, entry)
                                };
                                patches.push(patch);
                            }
                        }
                        ClaudeContentItem::ToolResult { .. } | ClaudeContentItem::Unknown => {}
                    }
                }

                if let Some(key) = state_key
                    && let Some(state) = self.streaming_messages.get_mut(&key)
                {
                    for entry_index in consumed {
                        state.consume(entry_index);
                    }
                    if self.streaming_message_id.as_ref() != Some(&key) && state.fully_consumed() {
                        self.streaming_messages.remove(&key);
                    }
                }
            }
            ClaudeJson::User {
                message,
                is_synthetic,
                is_replay,
                ..
            } => {
                // Skip replay messages entirely - they're historical context from resumed sessions
                if *is_replay {
                    return patches;
                }

                if matches!(self.strategy, HistoryStrategy::AmpResume)
                    && message
                        .content
                        .items()
                        .any(|c| matches!(c, ClaudeContentItem::Text { .. }))
                {
                    let cur = entry_index_provider.current();
                    if cur > 0 {
                        // Remove each index once, highest first. Repeating
                        // `/entries/0` also empties the client's array, but a
                        // coalescing store keys patches by path: the repeats
                        // are no-ops there and every other entry survives the
                        // reset, so a reconnecting client sees stale rows.
                        for index in (0..cur).rev() {
                            patches.push(ConversationPatch::remove_diff(index.to_string()));
                        }
                        entry_index_provider.reset();
                        self.tool_map.clear();
                        self.task_meta.clear();
                    }

                    for item in message.content.items() {
                        if let ClaudeContentItem::Text { text } = item {
                            // No metadata: it only ever mirrored `content`.
                            let entry = NormalizedEntry {
                                timestamp: None,
                                entry_type: NormalizedEntryType::UserMessage,
                                content: text.clone(),
                                metadata: None,
                            };
                            let id = entry_index_provider.next();
                            patches.push(ConversationPatch::add_normalized_entry(id, entry));
                        }
                    }
                }

                if *is_synthetic {
                    for item in message.content.items() {
                        if let ClaudeContentItem::Text { text } = item {
                            let entry = NormalizedEntry {
                                timestamp: None,
                                entry_type: NormalizedEntryType::SystemMessage,
                                content: text.clone(),
                                metadata: None,
                            };
                            let id = entry_index_provider.next();
                            patches.push(ConversationPatch::add_normalized_entry(id, entry));
                        }
                    }
                }

                if let Some(mut text) = message.content.as_text().cloned() {
                    if text.starts_with("<local-command-stdout>")
                        && text.ends_with("</local-command-stdout>")
                    {
                        text = text
                            .trim_start_matches("<local-command-stdout>")
                            .trim_end_matches("</local-command-stdout>")
                            .to_string();
                    }
                    patches.push(add_system_message(text.clone(), entry_index_provider));
                }

                for item in message.content.items() {
                    if let ClaudeContentItem::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = item
                        && let Some(info) = self.tool_map.get(tool_use_id).cloned()
                    {
                        let is_command = matches!(info.tool_data, ClaudeToolData::Bash { .. });

                        let _display_tool_name = if is_command {
                            info.tool_name.clone()
                        } else {
                            let raw_name = info.tool_data.get_name().to_string();
                            if raw_name.starts_with("mcp__") {
                                let parts: Vec<&str> = raw_name.split("__").collect();
                                if parts.len() >= 3 {
                                    format!("mcp:{}:{}", parts[1], parts[2])
                                } else {
                                    raw_name
                                }
                            } else {
                                raw_name
                            }
                        };

                        if is_command {
                            let content_str = if let Some(s) = content.as_str() {
                                s.to_string()
                            } else {
                                content.to_string()
                            };

                            let result = if let Ok(result) =
                                serde_json::from_str::<AmpBashResult>(&content_str)
                            {
                                Some(crate::logs::CommandRunResult {
                                    exit_status: Some(crate::logs::CommandExitStatus::ExitCode {
                                        code: result.exit_code,
                                    }),
                                    output: Some(result.output),
                                })
                            } else {
                                Some(crate::logs::CommandRunResult {
                                    exit_status: (*is_error).map(|is_error| {
                                        crate::logs::CommandExitStatus::Success {
                                            success: !is_error,
                                        }
                                    }),
                                    output: Some(content_str),
                                })
                            };

                            let status = if is_error.unwrap_or(false) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Success
                            };

                            // A backgrounded command only gets its launch ack
                            // here; `task_notification` settles it later and
                            // needs this output to keep the row intact.
                            if let Some(meta) = self.task_meta.get_mut(tool_use_id) {
                                meta.command_result = result.clone();
                            }

                            let entry = Self::tool_use_entry(
                                info.tool_name.clone(),
                                ActionType::CommandRun {
                                    command: info.content.clone(),
                                    result,
                                    category: CommandCategory::from_command(&info.content),
                                },
                                status,
                                info.content.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        } else if matches!(info.tool_data, ClaudeToolData::Task { .. }) {
                            // A background task's tool_result is only the launch
                            // ack; the task keeps running and finishes via
                            // `task_notification`. Finalizing here would flash
                            // Success and drop the stop capability mid-run.
                            let is_background_launch_ack = self
                                .task_meta
                                .get(tool_use_id)
                                .is_some_and(|meta| meta.task_id.is_some() && !meta.finished);
                            if !is_background_launch_ack {
                                // Handle Task tool results - capture subagent output
                                let (res_type, res_value) =
                                    Self::normalize_claude_tool_result_value(content);

                                let status = if is_error.unwrap_or(false) {
                                    ToolStatus::Failed
                                } else {
                                    ToolStatus::Success
                                };

                                let (subagent_type, task_desc) = Self::task_tool_fields(&info);
                                let meta = self.task_meta.remove(tool_use_id).unwrap_or_default();
                                let entry = Self::tool_use_entry(
                                    info.tool_name.clone(),
                                    ActionType::TaskCreate {
                                        description: task_desc
                                            .unwrap_or_else(|| info.content.clone()),
                                        subagent_type,
                                        result: Some(crate::logs::ToolResult {
                                            r#type: res_type,
                                            value: res_value,
                                        }),
                                        last_activity: meta.last_activity.clone(),
                                        duration_ms: meta.duration_ms,
                                        control: meta.control(),
                                    },
                                    status,
                                    info.content.clone(),
                                );
                                patches.push(ConversationPatch::replace(info.entry_index, entry));
                            }
                        } else if matches!(
                            info.tool_data,
                            ClaudeToolData::Unknown { .. }
                                | ClaudeToolData::Oracle { .. }
                                | ClaudeToolData::Mermaid { .. }
                                | ClaudeToolData::CodebaseSearchAgent { .. }
                                | ClaudeToolData::NotebookEdit { .. }
                        ) {
                            let (res_type, res_value) =
                                Self::normalize_claude_tool_result_value(content);

                            let args_to_show = serde_json::to_value(&info.tool_data)
                                .ok()
                                .and_then(|v| serde_json::from_value::<ClaudeToolWithInput>(v).ok())
                                .map(|w| w.input)
                                .unwrap_or(serde_json::Value::Null);

                            let tool_name = info.tool_data.get_name().to_string();
                            let is_mcp = tool_name.starts_with("mcp__");
                            let label = if is_mcp {
                                let parts: Vec<&str> = tool_name.split("__").collect();
                                if parts.len() >= 3 {
                                    format!("mcp:{}:{}", parts[1], parts[2])
                                } else {
                                    tool_name.clone()
                                }
                            } else {
                                tool_name.clone()
                            };

                            let status = if is_error.unwrap_or(false) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Success
                            };

                            let entry = Self::tool_use_entry(
                                label.clone(),
                                ActionType::Tool {
                                    tool_name: label,
                                    arguments: Some(args_to_show),
                                    result: Some(crate::logs::ToolResult {
                                        r#type: res_type,
                                        value: res_value,
                                    }),
                                },
                                status,
                                info.content.clone(),
                            );
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        } else if matches!(
                            Self::extract_action_type(&info.tool_data, worktree_path),
                            ActionType::FileEdit { .. }
                                | ActionType::FileRead { .. }
                                | ActionType::ImageView { .. }
                        ) {
                            // Write/Edit/Read results also settle their entries.
                            // Artifact discovery must not mistake the initial
                            // tool request for a successfully written file.
                            let status = if is_error.unwrap_or(false) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Success
                            };
                            let (entry, _, _) =
                                Self::build_tool_use_entry(&info.tool_data, worktree_path, status);
                            patches.push(ConversationPatch::replace(info.entry_index, entry));
                        }
                        // Note: With control protocol, denials are handled via protocol messages
                        // rather than error content parsing

                        // Persist base64 image blocks (screenshots from MCP tools,
                        // reads of files outside the workspace, …) into
                        // `.vibe-attachments/` and surface each as an inline image
                        // entry. Reads of in-workspace images already render via
                        // their own ImageView tool entry — skip those to avoid
                        // showing the same image twice.
                        let read_shows_inline = matches!(
                            Self::extract_action_type(&info.tool_data, worktree_path),
                            ActionType::ImageView { ref path }
                                if !std::path::Path::new(path).is_absolute()
                        );
                        if !read_shows_inline {
                            for (mime, data) in images::extract_base64_image_blocks(content) {
                                if let Some(rel_path) =
                                    images::store_base64_image(worktree_path, &mime, &data)
                                {
                                    let entry = Self::tool_use_entry(
                                        "image".to_string(),
                                        ActionType::ImageView {
                                            path: rel_path.clone(),
                                        },
                                        ToolStatus::Success,
                                        rel_path,
                                    );
                                    patches.push(ConversationPatch::add_normalized_entry(
                                        entry_index_provider.next(),
                                        entry,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            ClaudeJson::ToolUse { tool_data, id, .. } => {
                let (entry, tool_name_value, content_text) =
                    Self::build_tool_use_entry(tool_data, worktree_path, ToolStatus::Created);
                let existing = self.tool_map.get(id);
                let (idx, is_new) = if let Some(info) = existing {
                    (info.entry_index, false)
                } else {
                    (entry_index_provider.next(), true)
                };
                let patch = if is_new {
                    ConversationPatch::add_normalized_entry(idx, entry)
                } else {
                    ConversationPatch::replace(idx, entry)
                };
                patches.push(patch);

                self.tool_map.insert(
                    id.clone(),
                    ClaudeToolCallInfo {
                        entry_index: idx,
                        tool_name: tool_name_value,
                        tool_data: tool_data.clone(),
                        content: content_text,
                    },
                );
            }
            ClaudeJson::ToolResult { .. } => {
                // Add proper ToolResult support to NormalizedEntry when the type system supports it
            }
            ClaudeJson::StreamEvent {
                event,
                parent_tool_use_id,
                ..
            } => match event {
                ClaudeStreamEvent::MessageStart { message } => {
                    if message.role == "assistant" {
                        if let Some(patch) = extract_model_name(self, message, entry_index_provider)
                        {
                            patches.push(patch);
                        }

                        // A new message means earlier ones already matched by an
                        // `assistant` event are over, even if a block of theirs
                        // was never matched (thinking omitted from the final
                        // message); keeping them would leak and defeat the
                        // single-pending fallback below.
                        self.streaming_messages.retain(|_, state| {
                            !state.contents.values().any(|content| content.consumed)
                        });
                        if let Some(message_id) = message.id.clone() {
                            self.streaming_messages.insert(
                                message_id.clone(),
                                StreamingMessageState::new(message.role.clone()),
                            );
                            self.streaming_message_id = Some(message_id);
                        } else {
                            self.streaming_message_id = None;
                        }
                    } else {
                        self.streaming_message_id = None;
                    }
                }
                ClaudeStreamEvent::ContentBlockStart {
                    index,
                    content_block,
                } => {
                    if let Some(state) = self
                        .streaming_message_id
                        .as_ref()
                        .and_then(|id| self.streaming_messages.get_mut(id))
                    {
                        state.content_block_start(*index, content_block.clone());
                    }
                }
                ClaudeStreamEvent::ContentBlockDelta { index, delta } => {
                    if let Some(state) = self
                        .streaming_message_id
                        .as_ref()
                        .and_then(|id| self.streaming_messages.get_mut(id))
                        && let Some(patch) = state.apply_content_block_delta(
                            *index,
                            delta,
                            worktree_path,
                            entry_index_provider,
                            &mut self.last_assistant_message,
                        )
                    {
                        patches.push(patch);
                    }
                }
                ClaudeStreamEvent::ContentBlockStop { .. } => {}
                ClaudeStreamEvent::MessageDelta { usage, .. } => {
                    // do not report context token usage for subagents
                    if parent_tool_use_id.is_none()
                        && let Some(usage) = usage
                    {
                        let input_tokens = usage.input_tokens.unwrap_or(0)
                            + usage.cache_creation_input_tokens.unwrap_or(0)
                            + usage.cache_read_input_tokens.unwrap_or(0);
                        let output_tokens = usage.output_tokens.unwrap_or(0);
                        let total_tokens = input_tokens + output_tokens;
                        self.context_tokens_used = total_tokens as u32;

                        patches.push(self.add_token_usage_entry(entry_index_provider));
                    }
                }
                ClaudeStreamEvent::MessageStop => {
                    // Do NOT drop the streaming state here. Some Claude Code
                    // versions emit `message_stop` BEFORE the final non-partial
                    // `assistant` message; that message reuses the streamed entry
                    // indices held in `streaming_messages` to avoid rendering the
                    // whole response twice. Let the `assistant` handler be the sole
                    // consumer that removes the state; only clear the active id
                    // pointer here so later content blocks aren't misattributed.
                    // A message whose blocks were all matched already (one
                    // `assistant` event per block) is finished: drop its state.
                    if let Some(id) = self.streaming_message_id.take()
                        && self
                            .streaming_messages
                            .get(&id)
                            .is_some_and(StreamingMessageState::fully_consumed)
                    {
                        self.streaming_messages.remove(&id);
                    }
                }
                ClaudeStreamEvent::Unknown => {}
            },
            ClaudeJson::Result {
                is_error,
                api_error_status,
                model_usage,
                subtype,
                result,
                ..
            } => {
                // get the real model context window and correct the context usage entry
                if let Some(context_window) = model_usage.as_ref().and_then(|model_usage| {
                    self.main_model_name
                        .as_ref()
                        .and_then(|name| model_usage.get(name))
                        .and_then(|usage| usage.context_window)
                }) {
                    self.main_model_context_window = context_window;
                    patches.push(self.add_token_usage_entry(entry_index_provider));
                }

                // Fallback rate-limit detection for the terminating Result when
                // the structured `rate_limit_event` was not seen (older CLI
                // versions). A 429 is an authoritative machine signal; the text
                // match is a last resort for CLIs that surface neither. When a
                // structured event already reported the limit (and its exact
                // reset time), skip this to avoid a second, time-less entry.
                if is_error.unwrap_or(false) && !self.rate_limit_reported {
                    let haystack = result
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| serde_json::to_string(claude_json).unwrap_or_default())
                        .to_lowercase();
                    let rate_limited = *api_error_status == Some(429)
                        || haystack.contains("usage limit")
                        || haystack.contains("rate limit")
                        || haystack.contains("rate_limit")
                        || haystack.contains("session limit");
                    if rate_limited {
                        let entry = NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::RateLimitInfo(
                                crate::logs::RateLimitInfo {
                                    limit_reached: true,
                                    resets_at: None,
                                    scope: None,
                                },
                            ),
                            content: "Usage rate limit reached".to_string(),
                            metadata: None,
                        };
                        let idx = entry_index_provider.next();
                        patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                        self.rate_limit_reported = true;
                    }
                }

                if matches!(self.strategy, HistoryStrategy::AmpResume) && is_error.unwrap_or(false)
                {
                    let entry = NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::ErrorMessage {
                            error_type: NormalizedEntryError::Other,
                        },
                        // No metadata: `content` is already the whole event.
                        content: serde_json::to_string(claude_json)
                            .unwrap_or_else(|_| "error".to_string()),
                        metadata: None,
                    };
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                } else if matches!(subtype.as_deref(), Some("success"))
                    && let Some(text) = result.as_ref().and_then(|v| v.as_str())
                    && !text.is_empty()
                    && self.last_assistant_message.is_none()
                {
                    // Fallback for executors/modes that DON'T stream an assistant
                    // message: surface the final `result` text as the answer. When
                    // an assistant message WAS streamed, the `result` field only
                    // echoes it, so emitting it again duplicates the whole response.
                    //
                    // We deliberately do NOT try a substring/contains comparison
                    // here: the `result` text can differ from the streamed text by
                    // U+FFFD replacement chars (a multi-byte UTF-8 char split across
                    // stdout read chunks) or trailing whitespace, which made the old
                    // `!message.contains(text)` guard fire and render the response
                    // twice. Presence of any streamed assistant message is the
                    // reliable signal that the result is redundant.
                    let entry = NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::AssistantMessage,
                        content: text.to_string(),
                        metadata: Some(
                            serde_json::to_value(claude_json).unwrap_or(serde_json::Value::Null),
                        ),
                    };
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                }
            }
            ClaudeJson::ApprovalRequested {
                tool_call_id,
                tool_name: _,
                approval_id,
            } => {
                self.replace_tool_entry_status(
                    tool_call_id,
                    ToolStatus::PendingApproval {
                        approval_id: approval_id.clone(),
                    },
                    worktree_path,
                    &mut patches,
                );
            }
            ClaudeJson::ApprovalResponse {
                tool_call_id,
                tool_name,
                approval_status,
            } => {
                if let Some(status) = ToolStatus::from_approval_status(approval_status) {
                    self.replace_tool_entry_status(
                        tool_call_id,
                        status,
                        worktree_path,
                        &mut patches,
                    );
                }

                let entry_opt = match approval_status {
                    ApprovalStatus::Pending | ApprovalStatus::Approved => None,
                    ApprovalStatus::Denied { reason } => Some(NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::UserFeedback {
                            denied_tool: tool_name.clone(),
                        },
                        content: reason
                            .as_ref()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "User denied this tool use request".to_string()),
                        metadata: None,
                    }),
                    ApprovalStatus::TimedOut => Some(NormalizedEntry {
                        timestamp: None,
                        entry_type: NormalizedEntryType::ErrorMessage {
                            error_type: NormalizedEntryError::Other,
                        },
                        content: format!("Approval timed out for tool {tool_name}"),
                        metadata: None,
                    }),
                };

                if let Some(entry) = entry_opt {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                }
            }
            ClaudeJson::QuestionResponse {
                tool_call_id,
                tool_name: _,
                question_status,
            } => {
                let status = ToolStatus::from_question_status(question_status);
                self.replace_tool_entry_status(tool_call_id, status, worktree_path, &mut patches);
                let entry_opt = match question_status {
                    QuestionStatus::Answered { answers } => {
                        let qa_pairs: Vec<AnsweredQuestion> = answers
                            .iter()
                            .map(|qa| AnsweredQuestion {
                                question: qa.question.clone(),
                                answer: qa.answer.clone(),
                            })
                            .collect();
                        Some(NormalizedEntry {
                            timestamp: None,
                            entry_type: NormalizedEntryType::UserAnsweredQuestions {
                                answers: qa_pairs,
                            },
                            content: format!(
                                "Answered {} question{}",
                                answers.len(),
                                if answers.len() != 1 { "s" } else { "" }
                            ),
                            metadata: None,
                        })
                    }
                    QuestionStatus::TimedOut => None,
                };

                if let Some(entry) = entry_opt {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                }
            }
            ClaudeJson::Unknown { data } => {
                tracing::debug!(?data, "Unrecognized Claude JSON message");
            }
            ClaudeJson::RateLimitEvent {
                rate_limit_info, ..
            } => {
                // Authoritative, machine-readable rate-limit signal. When it
                // reports a hard rejection, emit a RateLimitInfo entry carrying
                // the exact reset time so the exit monitor schedules a precise
                // resume instead of the conservative 5h fallback.
                if let Some(entry) = Self::rate_limit_entry_from_event(rate_limit_info.as_ref()) {
                    let idx = entry_index_provider.next();
                    patches.push(ConversationPatch::add_normalized_entry(idx, entry));
                    self.rate_limit_reported = true;
                }
            }
            ClaudeJson::ToolProgress { .. }
            | ClaudeJson::ControlRequest { .. }
            | ClaudeJson::ControlResponse { .. }
            | ClaudeJson::ControlCancelRequest { .. } => {}
        }
        patches
    }
    /// Generate concise, readable content for tool usage using structured data
    fn generate_concise_content(
        tool_data: &ClaudeToolData,
        action_type: &ActionType,
        worktree_path: &str,
    ) -> String {
        match action_type {
            ActionType::FileRead { path } => path.to_string(),
            ActionType::ImageView { path } => path.to_string(),
            ActionType::FileEdit { path, .. } => path.to_string(),
            ActionType::CommandRun { command, .. } => command.to_string(),
            ActionType::Search { query } => query.to_string(),
            ActionType::WebFetch { url } => url.to_string(),
            ActionType::TaskCreate { description, .. } => {
                if description.is_empty() {
                    "Task".to_string()
                } else {
                    format!("Task: `{description}`")
                }
            }
            ActionType::Tool { .. } => match tool_data {
                ClaudeToolData::NotebookEdit { notebook_path, .. } => {
                    format!("`{}`", make_path_relative(notebook_path, worktree_path))
                }
                ClaudeToolData::Unknown { .. } => {
                    let name = tool_data.get_name();
                    if name.starts_with("mcp__") {
                        let parts: Vec<&str> = name.split("__").collect();
                        if parts.len() >= 3 {
                            return format!("mcp:{}:{}", parts[1], parts[2]);
                        }
                    }
                    name.to_string()
                }
                _ => tool_data.get_name().to_string(),
            },
            ActionType::PlanPresentation { plan } => plan.clone(),
            ActionType::TodoManagement { .. } => "TODO list updated".to_string(),
            ActionType::AskUserQuestion { questions } => {
                if questions.len() == 1 {
                    questions[0].question.clone()
                } else {
                    format!("{} questions", questions.len())
                }
            }
            ActionType::Other { description: _ } => match tool_data {
                ClaudeToolData::LS { path } => {
                    let relative_path = make_path_relative(path, worktree_path);
                    if relative_path.is_empty() {
                        "List directory".to_string()
                    } else {
                        format!("List directory: {relative_path}")
                    }
                }
                ClaudeToolData::Glob { pattern, path, .. } => {
                    if let Some(search_path) = path {
                        format!(
                            "Find files: `{}` in {}",
                            pattern,
                            make_path_relative(search_path, worktree_path)
                        )
                    } else {
                        format!("Find files: `{pattern}`")
                    }
                }
                ClaudeToolData::Oracle { task, .. } => {
                    if let Some(t) = task {
                        format!("Oracle: `{t}`")
                    } else {
                        "Oracle".to_string()
                    }
                }
                ClaudeToolData::Mermaid { .. } => "Mermaid diagram".to_string(),
                ClaudeToolData::CodebaseSearchAgent { query, path, .. } => {
                    match (query.as_ref(), path.as_ref()) {
                        (Some(q), Some(p)) if !q.is_empty() && !p.is_empty() => format!(
                            "Codebase search: `{}` in {}",
                            q,
                            make_path_relative(p, worktree_path)
                        ),
                        (Some(q), _) if !q.is_empty() => format!("Codebase search: `{q}`"),
                        _ => "Codebase search".to_string(),
                    }
                }
                ClaudeToolData::UndoEdit { path, .. } => {
                    if let Some(p) = path.as_ref() {
                        let rel = make_path_relative(p, worktree_path);
                        if rel.is_empty() {
                            "Undo edit".to_string()
                        } else {
                            format!("Undo edit: `{rel}`")
                        }
                    } else {
                        "Undo edit".to_string()
                    }
                }
                _ => tool_data.get_name().to_string(),
            },
        }
    }

    fn add_token_usage_entry(
        &mut self,
        entry_index_provider: &EntryIndexProvider,
    ) -> json_patch::Patch {
        let entry = NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::TokenUsageInfo(crate::logs::TokenUsageInfo {
                total_tokens: self.context_tokens_used,
                model_context_window: self.main_model_context_window,
            }),
            content: format!(
                "Tokens used: {} / Context window: {}",
                self.context_tokens_used, self.main_model_context_window
            ),
            metadata: None,
        };
        let idx = entry_index_provider.next();
        ConversationPatch::add_normalized_entry(idx, entry)
    }
}

fn add_system_message(
    content: String,
    entry_index_provider: &EntryIndexProvider,
) -> json_patch::Patch {
    let entry = NormalizedEntry {
        timestamp: None,
        entry_type: NormalizedEntryType::SystemMessage,
        content,
        metadata: None,
    };
    let id = entry_index_provider.next();
    ConversationPatch::add_normalized_entry(id, entry)
}

fn extract_model_name(
    processor: &mut ClaudeLogProcessor,
    message: &ClaudeMessage,
    entry_index_provider: &EntryIndexProvider,
) -> Option<json_patch::Patch> {
    if processor.model_name.is_none()
        && let Some(model) = message.model.as_ref()
    {
        processor.model_name = Some(model.clone());
        let entry = NormalizedEntry {
            timestamp: None,
            entry_type: NormalizedEntryType::SystemMessage,
            content: format!("System initialized with model: {model}"),
            metadata: None,
        };
        let id = entry_index_provider.next();
        Some(ConversationPatch::add_normalized_entry(id, entry))
    } else {
        None
    }
}

struct StreamingMessageState {
    role: String,
    contents: HashMap<usize, StreamingContentState>,
}

impl StreamingMessageState {
    fn new(role: String) -> Self {
        Self {
            role,
            contents: HashMap::new(),
        }
    }

    fn content_block_start(&mut self, index: usize, content_block: ClaudeContentItem) {
        if let Some(state) = StreamingContentState::from_content_block(content_block) {
            self.contents.insert(index, state);
        }
    }

    fn apply_content_block_delta(
        &mut self,
        index: usize,
        delta: &ClaudeContentBlockDelta,
        worktree_path: &str,
        entry_index_provider: &EntryIndexProvider,
        last_assistant_message: &mut Option<String>,
    ) -> Option<json_patch::Patch> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.contents.entry(index) {
            let new_state = StreamingContentState::from_delta(delta)?;
            e.insert(new_state);
        }

        let entry_state = self.contents.get_mut(&index)?;
        entry_state.apply_content_delta(delta);

        let content_item = entry_state.to_content_item();
        let entry = ClaudeLogProcessor::content_item_to_normalized_entry(
            &content_item,
            &self.role,
            worktree_path,
            last_assistant_message,
        )?;

        if let Some(existing_index) = entry_state.entry_index {
            Some(ConversationPatch::replace(existing_index, entry))
        } else {
            let entry_index = entry_index_provider.next();
            entry_state.entry_index = Some(entry_index);
            Some(ConversationPatch::add_normalized_entry(entry_index, entry))
        }
    }

    fn consume(&mut self, entry_index: usize) {
        for state in self.contents.values_mut() {
            if state.entry_index == Some(entry_index) {
                state.consumed = true;
            }
        }
    }

    /// Every streamed entry has been matched by an `assistant` event.
    fn fully_consumed(&self) -> bool {
        self.contents
            .values()
            .all(|state| state.consumed || state.entry_index.is_none())
    }

    /// Entry indices allocated during streaming, split into per-kind FIFO queues
    /// ordered by content-block (stream) index. The final `assistant` message
    /// pops these by item kind so that blocks omitted from the final message
    /// (e.g. `thinking` on extended-thinking turns) don't shift the mapping and
    /// cause the visible text to reuse the wrong streamed entry.
    fn entry_indices_by_kind(&self) -> (VecDeque<usize>, VecDeque<usize>) {
        let mut ordered: Vec<(usize, StreamingContentKind, usize)> = self
            .contents
            .iter()
            .filter(|(_, state)| !state.consumed)
            .filter_map(|(idx, state)| state.entry_index.map(|ei| (*idx, state.kind, ei)))
            .collect();
        ordered.sort_by_key(|(stream_index, _, _)| *stream_index);

        let mut text = VecDeque::new();
        let mut thinking = VecDeque::new();
        for (_, kind, entry_index) in ordered {
            match kind {
                StreamingContentKind::Text => text.push_back(entry_index),
                StreamingContentKind::Thinking => thinking.push_back(entry_index),
            }
        }
        (text, thinking)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamingContentKind {
    Text,
    Thinking,
}

struct StreamingContentState {
    kind: StreamingContentKind,
    buffer: String,
    entry_index: Option<usize>,
    // Running estimate of thinking tokens, accumulated from thinking deltas
    // that carry no visible text (redacted/extended thinking).
    thinking_tokens: u64,
    // Matched by an `assistant` event already; later events skip it.
    consumed: bool,
}

impl StreamingContentState {
    fn from_content_block(content_block: ClaudeContentItem) -> Option<Self> {
        match content_block {
            ClaudeContentItem::Text { text } => Some(Self {
                kind: StreamingContentKind::Text,
                buffer: text,
                entry_index: None,
                thinking_tokens: 0,
                consumed: false,
            }),
            ClaudeContentItem::Thinking { thinking } => Some(Self {
                kind: StreamingContentKind::Thinking,
                buffer: thinking,
                entry_index: None,
                thinking_tokens: 0,
                consumed: false,
            }),
            _ => None,
        }
    }

    fn from_delta(delta: &ClaudeContentBlockDelta) -> Option<Self> {
        match delta {
            ClaudeContentBlockDelta::TextDelta { .. } => Some(Self {
                kind: StreamingContentKind::Text,
                buffer: String::new(),
                entry_index: None,
                thinking_tokens: 0,
                consumed: false,
            }),
            ClaudeContentBlockDelta::ThinkingDelta { .. } => Some(Self {
                kind: StreamingContentKind::Thinking,
                buffer: String::new(),
                entry_index: None,
                thinking_tokens: 0,
                consumed: false,
            }),
            _ => None,
        }
    }

    fn apply_content_delta(&mut self, delta: &ClaudeContentBlockDelta) {
        match (self.kind, delta) {
            (StreamingContentKind::Text, ClaudeContentBlockDelta::TextDelta { text }) => {
                self.buffer.push_str(text);
            }
            (
                StreamingContentKind::Thinking,
                ClaudeContentBlockDelta::ThinkingDelta {
                    thinking,
                    estimated_tokens,
                },
            ) => {
                self.buffer.push_str(thinking);
                self.thinking_tokens += estimated_tokens.unwrap_or(0);
            }
            // Signature deltas are sent at the end of thinking blocks for verification;
            // they don't contain display content so we ignore them.
            (StreamingContentKind::Thinking, ClaudeContentBlockDelta::SignatureDelta { .. }) => {}
            _ => {
                tracing::warn!(
                    "Mismatched content types: delta {:?}, kind {:?}",
                    delta,
                    self.kind
                );
            }
        }
    }

    fn to_content_item(&self) -> ClaudeContentItem {
        match self.kind {
            StreamingContentKind::Text => ClaudeContentItem::Text {
                text: self.buffer.clone(),
            },
            // When the model streams redacted/extended thinking, the deltas
            // carry no visible text and only report a token estimate. Surface
            // that estimate as the thinking content so the single thinking
            // entry shows live progress instead of staying blank.
            StreamingContentKind::Thinking if self.buffer.is_empty() => {
                ClaudeContentItem::Thinking {
                    thinking: format!("*Thinking… (~{} tokens)*", self.thinking_tokens),
                }
            }
            StreamingContentKind::Thinking => ClaudeContentItem::Thinking {
                thinking: self.buffer.clone(),
            },
        }
    }
}

// Data structures for parsing Claude's JSON output format
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClaudeJson {
    System {
        subtype: Option<String>,
        session_id: Option<String>,
        cwd: Option<String>,
        tools: Option<Vec<serde_json::Value>>,
        model: Option<String>,
        #[serde(default, rename = "apiKeySource")]
        api_key_source: Option<String>,
        status: Option<String>,
        #[serde(default)]
        slash_commands: Vec<String>,
        #[serde(default)]
        plugins: Vec<ClaudePlugin>,
        #[serde(default)]
        agents: Vec<String>,
        #[serde(default)]
        task_id: Option<String>,
        #[serde(default)]
        tool_use_id: Option<String>,
        #[serde(default)]
        description: Option<String>,
        /// Generic task kind on `task_started` (`local_bash`, `local_agent`).
        #[serde(default)]
        task_type: Option<String>,
        /// Specific subagent role (`Explore`, `general-purpose`, …). Present
        /// alongside `task_type` on agent `task_started` events and on every
        /// `task_progress` — a separate field because serde aliases reject
        /// lines carrying both keys.
        #[serde(default)]
        subagent_type: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        last_tool_name: Option<String>,
        /// `task_progress` usage blob (`{total_tokens, tool_uses, duration_ms}`).
        #[serde(default)]
        usage: Option<serde_json::Value>,
        /// `task_notification` SDK transcript path; empty string for tasks
        /// without one (`local_bash`).
        #[serde(default)]
        output_file: Option<String>,
    },
    Assistant {
        message: ClaudeMessage,
        session_id: Option<String>,
        #[serde(default)]
        uuid: Option<String>,
        /// When the CLI finished this message (RFC 3339). Dates the entry, so
        /// a replayed log keeps the original time.
        #[serde(default)]
        timestamp: Option<String>,
    },
    User {
        message: ClaudeMessage,
        session_id: Option<String>,
        #[serde(default)]
        uuid: Option<String>,
        #[serde(default, rename = "isSynthetic")]
        is_synthetic: bool,
        #[serde(default, rename = "isReplay")]
        is_replay: bool,
    },
    ToolUse {
        id: String,
        tool_name: String,
        #[serde(flatten)]
        tool_data: ClaudeToolData,
        session_id: Option<String>,
    },
    ToolResult {
        result: serde_json::Value,
        is_error: Option<bool>,
        session_id: Option<String>,
    },
    StreamEvent {
        event: ClaudeStreamEvent,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
        #[serde(default)]
        uuid: Option<String>,
    },
    Result {
        #[serde(default)]
        subtype: Option<String>,
        #[serde(default, alias = "isError")]
        is_error: Option<bool>,
        /// HTTP status of the terminating API error, when the turn ended on one.
        /// `429` is an authoritative rate-limit signal independent of the
        /// (localized, version-dependent) error text.
        #[serde(default, alias = "apiErrorStatus")]
        api_error_status: Option<u16>,
        #[serde(default, alias = "durationMs")]
        duration_ms: Option<u64>,
        #[serde(default)]
        result: Option<serde_json::Value>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default, alias = "numTurns")]
        num_turns: Option<u32>,
        #[serde(default, alias = "sessionId")]
        session_id: Option<String>,
        #[serde(default, alias = "modelUsage")]
        model_usage: Option<HashMap<String, ClaudeModelUsage>>,
        #[serde(default)]
        usage: Option<ClaudeUsage>,
    },
    ApprovalRequested {
        tool_call_id: String,
        tool_name: String,
        approval_id: String,
    },
    ApprovalResponse {
        tool_call_id: String,
        tool_name: String,
        approval_status: ApprovalStatus,
    },
    QuestionResponse {
        tool_call_id: String,
        tool_name: String,
        question_status: QuestionStatus,
    },
    ControlRequest {
        request_id: String,
        request: ControlRequestType,
    },
    ControlResponse {
        response: ControlResponseType,
    },
    ControlCancelRequest {
        request_id: String,
    },
    RateLimitEvent {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        rate_limit_info: Option<serde_json::Value>,
    },
    ToolProgress {},
    // Catch-all for unknown message types
    #[serde(untagged)]
    Unknown {
        #[serde(flatten)]
        data: HashMap<String, serde_json::Value>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ClaudePlugin {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ClaudeMessage {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub message_type: Option<String>,
    pub role: String,
    pub model: Option<String>,
    pub content: ClaudeMessageContent,
    pub stop_reason: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ClaudeMessageContent {
    Array(Vec<ClaudeContentItem>),
    Text(String),
}

impl ClaudeMessageContent {
    fn items(&self) -> impl Iterator<Item = &ClaudeContentItem> {
        match self {
            ClaudeMessageContent::Array(items) => items.iter(),
            ClaudeMessageContent::Text(_) => [].iter(),
        }
    }

    fn as_text(&self) -> Option<&String> {
        match self {
            ClaudeMessageContent::Text(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ClaudeContentItem {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        #[serde(flatten)]
        tool_data: ClaudeToolData,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: serde_json::Value,
        is_error: Option<bool>,
    },
    // Claude Code may add content block types independently of vibe-kanban.
    // Ignore blocks we do not render instead of rejecting the entire assistant message.
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ClaudeStreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: ClaudeMessage },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: ClaudeContentItem,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta {
        index: usize,
        delta: ClaudeContentBlockDelta,
    },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: usize },
    #[serde(rename = "message_delta")]
    MessageDelta {
        #[serde(default)]
        delta: Option<ClaudeMessageDelta>,
        #[serde(default)]
        usage: Option<ClaudeUsage>,
    },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ClaudeContentBlockDelta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta {
        thinking: String,
        // Estimated thinking-token count for this delta. Present when the
        // model streams redacted/extended thinking that only reports progress
        // as a token estimate rather than visible text.
        #[serde(default)]
        estimated_tokens: Option<u64>,
    },
    #[serde(rename = "signature_delta")]
    SignatureDelta {
        #[serde(default)]
        signature: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ClaudeMessageDelta {
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ClaudeUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default, rename = "cache_creation_input_tokens")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, rename = "cache_read_input_tokens")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    pub service_tier: Option<String>,
}

/// Per-model usage statistics from result message
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeModelUsage {
    #[serde(default)]
    pub context_window: Option<u32>,
}

/// Structured tool data for Claude tools based on real samples
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "name", content = "input")]
pub enum ClaudeToolData {
    #[serde(rename = "TodoWrite", alias = "todo_write")]
    TodoWrite {
        todos: Vec<ClaudeTodoItem>,
    },
    #[serde(rename = "Task", alias = "task", alias = "Agent")]
    Task {
        subagent_type: Option<String>,
        description: Option<String>,
        prompt: Option<String>,
    },
    #[serde(rename = "Glob", alias = "glob")]
    Glob {
        #[serde(alias = "filePattern")]
        pattern: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },
    #[serde(rename = "LS", alias = "list_directory", alias = "ls")]
    LS {
        path: String,
    },
    #[serde(rename = "Read", alias = "read")]
    Read {
        #[serde(alias = "path")]
        file_path: String,
    },
    #[serde(rename = "Bash", alias = "bash")]
    Bash {
        #[serde(alias = "cmd", alias = "command_line")]
        command: String,
        #[serde(default)]
        description: Option<String>,
    },
    #[serde(rename = "Grep", alias = "grep")]
    Grep {
        pattern: String,
        #[serde(default)]
        output_mode: Option<String>,
        #[serde(default)]
        path: Option<String>,
    },
    ExitPlanMode {
        plan: String,
    },
    #[serde(rename = "Edit", alias = "edit_file")]
    Edit {
        #[serde(alias = "path")]
        file_path: String,
        #[serde(alias = "old_str")]
        old_string: Option<String>,
        #[serde(alias = "new_str")]
        new_string: Option<String>,
    },
    #[serde(rename = "MultiEdit", alias = "multi_edit")]
    MultiEdit {
        #[serde(alias = "path")]
        file_path: String,
        edits: Vec<ClaudeEditItem>,
    },
    #[serde(rename = "Write", alias = "create_file", alias = "write_file")]
    Write {
        #[serde(alias = "path")]
        file_path: String,
        content: String,
    },
    #[serde(rename = "NotebookEdit", alias = "notebook_edit")]
    NotebookEdit {
        notebook_path: String,
        new_source: String,
        edit_mode: String,
        #[serde(default)]
        cell_id: Option<String>,
    },
    #[serde(rename = "WebFetch", alias = "read_web_page")]
    WebFetch {
        url: String,
        #[serde(default)]
        prompt: Option<String>,
    },
    #[serde(rename = "WebSearch", alias = "web_search")]
    WebSearch {
        query: String,
        #[serde(default)]
        num_results: Option<u32>,
    },
    // Amp-only utilities for better UX
    #[serde(rename = "Oracle", alias = "oracle")]
    Oracle {
        #[serde(default)]
        task: Option<String>,
        #[serde(default)]
        files: Option<Vec<String>>,
        #[serde(default)]
        context: Option<String>,
    },
    #[serde(rename = "Mermaid", alias = "mermaid")]
    Mermaid {
        code: String,
    },
    #[serde(rename = "CodebaseSearchAgent", alias = "codebase_search_agent")]
    CodebaseSearchAgent {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        include: Option<Vec<String>>,
        #[serde(default)]
        exclude: Option<Vec<String>>,
        #[serde(default)]
        limit: Option<u32>,
    },
    #[serde(rename = "UndoEdit", alias = "undo_edit")]
    UndoEdit {
        #[serde(default, alias = "file_path")]
        path: Option<String>,
        #[serde(default)]
        steps: Option<u32>,
    },
    #[serde(rename = "TodoRead", alias = "todo_read")]
    TodoRead {},
    AskUserQuestion {
        questions: Vec<AskUserQuestionInputItem>,
    },
    #[serde(untagged)]
    Unknown {
        #[serde(flatten)]
        data: std::collections::HashMap<String, serde_json::Value>,
    },
}

// Helper structs for parsing tool_result content and generic tool input
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
struct ClaudeToolResultTextItem {
    text: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
struct ClaudeToolWithInput {
    #[serde(default)]
    input: serde_json::Value,
}

// Amp's claude-compatible Bash tool_result content format
// Example content (often delivered as a JSON string):
//   {"output":"...","exitCode":0}
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
struct AmpBashResult {
    #[serde(default)]
    output: String,
    #[serde(rename = "exitCode")]
    exit_code: i32,
}

#[derive(Debug, Clone)]
struct ClaudeToolCallInfo {
    entry_index: usize,
    tool_name: String,
    tool_data: ClaudeToolData,
    content: String,
}

/// Latest subagent activity reported by `task_progress` events, kept so
/// `task_notification` / tool_result replacements don't drop it.
#[derive(Debug, Clone, Default)]
struct ClaudeTaskMeta {
    last_activity: Option<String>,
    duration_ms: Option<u32>,
    /// Background task id from `task_started`. Foreground subagents never get
    /// one, which is exactly what gates the individual-stop capability.
    task_id: Option<String>,
    /// SDK transcript path from `task_notification` (empty for bash tasks).
    output_file: Option<String>,
    /// Last result rendered on a task-wrapped command entry, so a late
    /// `task_notification` can settle its status without dropping the output.
    command_result: Option<crate::logs::CommandRunResult>,
    /// Agent tasks stream JSONL while running; background shell tasks do not.
    has_live_transcript: bool,
    /// Set once `task_notification` reported a terminal status.
    finished: bool,
}

impl ClaudeTaskMeta {
    fn control(&self) -> Option<SubagentControl> {
        let task_id = self.task_id.clone()?;
        Some(SubagentControl {
            target: SubagentControlTarget::ClaudeCode {
                task_id,
                output_file: self.output_file.clone(),
            },
            can_open_transcript: self.has_live_transcript || self.output_file.is_some(),
            can_stop: !self.finished,
        })
    }
}

/// A single question from AskUserQuestion tool input.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AskUserQuestionInputItem {
    pub question: String,
    pub header: String,
    pub options: Vec<AskUserQuestionInputOption>,
    #[serde(rename = "multiSelect")]
    pub multi_select: bool,
}

/// An option for an AskUserQuestion question.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AskUserQuestionInputOption {
    pub label: String,
    pub description: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ClaudeTodoItem {
    #[serde(default)]
    pub id: Option<String>,
    pub content: String,
    pub status: String,
    #[serde(default)]
    pub priority: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct ClaudeEditItem {
    pub old_string: Option<String>,
    pub new_string: Option<String>,
}

impl ClaudeToolData {
    pub fn get_name(&self) -> &str {
        match self {
            ClaudeToolData::TodoWrite { .. } => "TodoWrite",
            ClaudeToolData::Task { .. } => "Task",
            ClaudeToolData::Glob { .. } => "Glob",
            ClaudeToolData::LS { .. } => "LS",
            ClaudeToolData::Read { .. } => "Read",
            ClaudeToolData::Bash { .. } => "Bash",
            ClaudeToolData::Grep { .. } => "Grep",
            ClaudeToolData::ExitPlanMode { .. } => "ExitPlanMode",
            ClaudeToolData::Edit { .. } => "Edit",
            ClaudeToolData::MultiEdit { .. } => "MultiEdit",
            ClaudeToolData::Write { .. } => "Write",
            ClaudeToolData::NotebookEdit { .. } => "NotebookEdit",
            ClaudeToolData::WebFetch { .. } => "WebFetch",
            ClaudeToolData::WebSearch { .. } => "WebSearch",
            ClaudeToolData::TodoRead { .. } => "TodoRead",
            ClaudeToolData::Oracle { .. } => "Oracle",
            ClaudeToolData::Mermaid { .. } => "Mermaid",
            ClaudeToolData::CodebaseSearchAgent { .. } => "CodebaseSearchAgent",
            ClaudeToolData::UndoEdit { .. } => "UndoEdit",
            ClaudeToolData::AskUserQuestion { .. } => "AskUserQuestion",
            ClaudeToolData::Unknown { data } => data
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn auto_effort_clears_the_profile_flag_and_round_trips_as_a_session_selection() {
        let mut claude: ClaudeCode =
            serde_json::from_value(serde_json::json!({"effort":"high"})).unwrap();
        let mut selection = claude.get_preset_options();
        selection.reasoning_id = Some("auto".to_string());
        claude.apply_overrides(&selection);
        assert_eq!(claude.effort, Some(ClaudeEffort::Auto));
        assert_eq!(
            claude.get_preset_options().reasoning_id.as_deref(),
            Some("auto")
        );
        let params = claude
            .build_command_builder()
            .await
            .unwrap()
            .params
            .unwrap();
        assert!(!params.iter().any(|arg| arg == "--effort"));
    }
    use crate::logs::utils::{EntryIndexProvider, patch::extract_normalized_entry_from_patch};

    #[cfg(unix)]
    #[tokio::test]
    async fn usage_cost_fallback_checks_auth_without_accepting_local_activity_stats() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("synthetic-cli.sh");
        std::fs::write(
            &script,
            r#"if [ "$1" = auth ]; then
printf '%s' "$USAGE_TEST_AUTH"
exit 1
fi
printf '%s' "$USAGE_TEST_OUTPUT"
"#,
        )
        .unwrap();
        let envelope = |result: &str| {
            serde_json::json!({
                "local_command":"usage", "is_error":false, "num_turns":0,
                "total_cost_usd":0, "result":result
            })
            .to_string()
        };
        for (output, auth, expected_login) in [
            (
                envelope("Total cost: $0.00\nUsage: 0 input, 0 output"),
                r#"{"loggedIn":false}"#,
                true,
            ),
            (
                envelope("Total cost: $0.00\nUsage: 0 input, 0 output"),
                r#"{"loggedIn":true}"#,
                false,
            ),
            (
                envelope("Total cost: $0.00\nUsage: 0 input, 0 output"),
                "unsupported auth command",
                false,
            ),
        ] {
            let claude: ClaudeCode = serde_json::from_value(serde_json::json!({
                "base_command_override": format!("sh {}", shlex::try_quote(script.to_str().unwrap()).unwrap()),
                "env": { "USAGE_TEST_AUTH": auth, "USAGE_TEST_OUTPUT": output }
            })).unwrap();
            let result = claude
                .read_account_usage_with_timeout(Duration::from_secs(2))
                .await;
            assert!(result.is_err());
            assert_eq!(
                matches!(result, Err(ExecutorError::AuthRequired(_))),
                expected_login
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn usage_timeout_stops_descendants_even_after_the_wrapper_exits() {
        for leader_exits in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let worker = dir.path().join("worker.sh");
            let wrapper = dir.path().join("wrapper.sh");
            let pid_file = dir.path().join("worker.pid");
            let stopped_file = dir.path().join("stopped");
            std::fs::write(
                &worker,
                r#"trap '' INT
trap 'printf stopped > "$USAGE_TEST_STOPPED"; exit 0' TERM
printf '%s' "$$" > "$USAGE_TEST_PID"
while :; do sleep 0.1; done
"#,
            )
            .unwrap();
            std::fs::write(
                &wrapper,
                "sh \"$USAGE_TEST_WORKER\" &\n[ \"$USAGE_TEST_LEADER_EXITS\" = true ] && exit 0\nwait\n",
            )
            .unwrap();
            let claude: ClaudeCode = serde_json::from_value(serde_json::json!({
                "base_command_override": format!("sh {}", shlex::try_quote(wrapper.to_str().unwrap()).unwrap()),
                "env": {
                    "USAGE_TEST_WORKER": worker,
                    "USAGE_TEST_PID": pid_file,
                    "USAGE_TEST_STOPPED": stopped_file,
                    "USAGE_TEST_LEADER_EXITS": leader_exits.to_string()
                }
            }))
            .unwrap();

            let result = claude
                .read_account_usage_with_timeout(Duration::from_secs(1))
                .await;
            let stopped = stopped_file.exists();
            if !stopped && let Ok(pid) = std::fs::read_to_string(&pid_file) {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid.trim()])
                    .status();
            }
            assert!(pid_file.exists(), "fixture worker must have started");
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Claude /usage timed out"),
                "leader_exits={leader_exits}"
            );
            assert!(
                stopped,
                "descendant must be stopped before returning; leader_exits={leader_exits}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn usage_process_group_preserves_output_and_rejects_failed_commands() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("usage.sh");
        std::fs::write(
            &script,
            "[ \"$TZ\" = UTC ] || exit 2\nprintf ignored >&2\nprintf '%s' \"$USAGE_TEST_OUTPUT\"\nexit \"$USAGE_TEST_EXIT\"\n",
        )
        .unwrap();
        let valid = serde_json::json!({
            "local_command": "usage", "num_turns": 0, "total_cost_usd": 0,
            "is_error": false, "result": "Current session: 25% used"
        })
        .to_string();
        for (output, exit, succeeds) in [
            (valid.as_str(), "0", true),
            (valid.as_str(), "1", false),
            ("invalid JSON", "0", false),
        ] {
            let claude: ClaudeCode = serde_json::from_value(serde_json::json!({
                "base_command_override": format!("sh {}", shlex::try_quote(script.to_str().unwrap()).unwrap()),
                "env": { "USAGE_TEST_OUTPUT": output, "USAGE_TEST_EXIT": exit, "TZ": "America/Los_Angeles" }
            }))
            .unwrap();
            let result = claude
                .read_account_usage_with_timeout(Duration::from_secs(2))
                .await;
            if succeeds {
                assert_eq!(result.unwrap()[0].used_percent, 25.0);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn suppresses_untrusted_workspace_warning_but_keeps_real_stderr() {
        use workspace_utils::log_msg::LogMsg;

        let msg_store = Arc::new(MsgStore::new());
        msg_store.push(LogMsg::Stderr(
            "Ignoring 51 permissions.allow entries from .claude/settings.".to_string(),
        ));
        msg_store.push(LogMsg::Stderr(
            "json: this workspace has not been trusted\nError: Claude process failed\n".to_string(),
        ));
        msg_store.push_finished();

        normalize_claude_stderr_logs(msg_store.clone(), EntryIndexProvider::test_new(), false)
            .await
            .unwrap();

        let entries: Vec<_> = msg_store
            .get_history()
            .into_iter()
            .filter_map(|msg| match msg {
                LogMsg::JsonPatch(patch) => extract_normalized_entry_from_patch(&patch),
                _ => None,
            })
            .map(|(_, entry)| entry)
            .collect();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Error: Claude process failed\n");
    }

    #[test]
    fn session_rules_extend_the_system_prompt_once() {
        let mut env = ExecutionEnv::new(Default::default(), false, String::new());
        let base = vec!["-p".to_string()];
        let mut args = base.clone();
        append_system_prompt(&mut args, &env);
        assert_eq!(args, base, "no rules, no flag");

        env.system_instructions = Some("[Artifacts]".into());
        let mut args = base.clone();
        append_system_prompt(&mut args, &env);
        assert_eq!(args, ["-p", "--append-system-prompt", "[Artifacts]"]);

        // A profile's own flag keeps its text and gains the rules.
        let mut args = vec!["--append-system-prompt".to_string(), "Be brief".to_string()];
        append_system_prompt(&mut args, &env);
        assert_eq!(args, ["--append-system-prompt", "Be brief\n\n[Artifacts]"]);
        let mut args = vec!["--append-system-prompt=Be brief".to_string()];
        append_system_prompt(&mut args, &env);
        assert_eq!(args, ["--append-system-prompt=Be brief\n\n[Artifacts]"]);
    }

    #[test]
    fn ccr_only_stderr_noise_stays_visible_without_the_router() {
        // Verbatim lines from a `ccr code` run.
        let dep = "(node:68593) [DEP0190] DeprecationWarning: Passing args to a child \
                   process with shell option true can lead to security vulnerabilities";
        let trace = "(Use `node --trace-deprecation ...` to show where the warning was created)";
        let connectors = "\u{26a0} claude.ai connectors are disabled because ANTHROPIC_API_KEY \
                          or another auth source is set";
        let unrecognized = "[claude-code:unrecognized_model] \
                            {\"model\":\"sailresearch,moonshotai/Kimi-K3\",\"query_source\":\"sdk\"}";

        // Node deprecation chatter is noise regardless of the router.
        for line in [dep, trace] {
            assert!(is_suppressed_stderr_line(line, false), "{line}");
            assert!(is_suppressed_stderr_line(line, true), "{line}");
        }

        // These two are expected under CCR but real signal without it: billing
        // fell back to the API key, or the model name is wrong.
        for line in [connectors, unrecognized] {
            assert!(is_suppressed_stderr_line(line, true), "{line}");
            assert!(!is_suppressed_stderr_line(line, false), "{line}");
        }

        // Genuine failures are never swallowed.
        assert!(!is_suppressed_stderr_line(
            "Error: Claude process failed",
            true
        ));
    }

    #[test]
    fn ccr_config_becomes_a_provider_scoped_model_selector() {
        let raw = r#"{
            "Providers": [
                {"name": "openrouter", "models": ["google/gemma-4-31b-it"]},
                {"name": "sailresearch", "models": ["moonshotai/Kimi-K3"]},
                {"name": "empty", "models": []}
            ],
            "Router": {"default": "sailresearch,moonshotai/Kimi-K3"}
        }"#;

        let selector = parse_ccr_model_selector(raw).expect("selector");

        // Providers without models would render an empty submenu.
        assert_eq!(
            selector
                .providers
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["openrouter", "sailresearch"]
        );

        let kimi = selector
            .models
            .iter()
            .find(|m| m.id == "moonshotai/Kimi-K3")
            .expect("kimi listed");
        assert_eq!(kimi.provider_id.as_deref(), Some("sailresearch"));
        assert_eq!(
            kimi.reasoning_options
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>(),
            slash_commands::CLAUDE_EFFORT_LEVELS.to_vec()
        );

        // CCR's `provider,model` becomes the selector's `provider/model`, and a
        // model id containing slashes has to survive the round trip intact.
        assert_eq!(
            selector.default_model.as_deref(),
            Some("sailresearch/moonshotai/Kimi-K3")
        );
        assert_eq!(
            selector_model_id_to_ccr("sailresearch/moonshotai/Kimi-K3"),
            "sailresearch,moonshotai/Kimi-K3"
        );
    }

    #[test]
    fn ccr_empty_router_default_leaves_routing_to_ccr() {
        let raw = r#"{
            "Providers": [{"name": "openrouter", "models": ["openai/gpt-oss-120b"]}],
            "Router": {"default": ""}
        }"#;

        let selector = parse_ccr_model_selector(raw).expect("selector");
        assert!(selector.default_model.is_none());

        // No providers at all is not a usable catalog.
        assert!(parse_ccr_model_selector(r#"{"Providers": []}"#).is_none());
    }

    #[tokio::test]
    async fn ccr_model_is_passed_in_router_notation() {
        async fn model_args(router: bool, model: &str) -> String {
            let claude = ClaudeCode {
                claude_code_router: Some(router),
                plan: None,
                approvals: None,
                dont_ask: None,
                model: Some(model.to_string()),
                effort: None,
                agent: None,
                append_prompt: AppendPrompt::default(),
                dangerously_skip_permissions: None,
                cmd: crate::command::CmdOverrides {
                    base_command_override: None,
                    additional_params: None,
                    env: None,
                },
                approvals_service: None,
                disable_api_key: None,
                auto_resume_on_limit: None,
            };
            format!(
                "{:?}",
                claude
                    .build_command_builder()
                    .await
                    .expect("builder")
                    .build_initial()
                    .expect("params")
            )
        }

        let routed = model_args(true, "sailresearch/moonshotai/Kimi-K3").await;
        assert!(
            routed.contains(r#""--model", "sailresearch,moonshotai/Kimi-K3""#),
            "expected router notation, got {routed}"
        );

        // Without the router the id is forwarded verbatim.
        let direct = model_args(false, "openrouter/some-model").await;
        assert!(
            direct.contains(r#""--model", "openrouter/some-model""#),
            "expected verbatim model id, got {direct}"
        );
    }

    #[test]
    fn unsupported_live_models_preserve_cached_selector() {
        let mut selector = default_discovered_options(false).model_selector;
        selector.models[0].id = "cached-model".to_string();
        selector.default_model = Some("cached-model".to_string());

        assert!(!apply_live_models(&mut selector, None));
        assert_eq!(selector.models[0].id, "cached-model");
        assert_eq!(selector.default_model.as_deref(), Some("cached-model"));
    }

    #[tokio::test]
    async fn permission_params_auto_allows_questions_dont_ask_blocks() {
        let auto: ClaudeCode = serde_json::from_str("{}").unwrap();
        let params = auto.build_command_builder().await.unwrap().params.unwrap();
        assert!(params.iter().any(|p| p == "--permission-prompt-tool=stdio"));
        assert!(!params.iter().any(|p| p.contains("disallowedTools")));

        let dont_ask: ClaudeCode = serde_json::from_str(r#"{"dont_ask": true}"#).unwrap();
        let params = dont_ask
            .build_command_builder()
            .await
            .unwrap()
            .params
            .unwrap();
        assert!(
            params
                .iter()
                .any(|p| p == "--disallowedTools=AskUserQuestion")
        );
        assert!(
            !params
                .iter()
                .any(|p| p.contains("--permission-prompt-tool"))
        );
    }

    #[tokio::test]
    async fn dont_ask_starts_in_bypass_mode_without_dangerous_flag() {
        for config in [
            serde_json::json!({"dont_ask": true}),
            serde_json::json!({
                "dont_ask": true,
                "dangerously_skip_permissions": false,
            }),
        ] {
            let claude: ClaudeCode = serde_json::from_value(config).unwrap();
            let params = claude
                .build_command_builder()
                .await
                .unwrap()
                .params
                .unwrap();
            assert!(
                params
                    .iter()
                    .any(|p| p == "--permission-mode=bypassPermissions"),
                "the CLI must allow the bypass mode sent by spawn_internal: {params:?}"
            );
            assert!(!params.iter().any(|p| p == "--dangerously-skip-permissions"));
            assert_eq!(claude.permission_mode(), PermissionMode::BypassPermissions);
        }
    }

    #[tokio::test]
    async fn discovery_failure_keeps_fallback_and_finishes_loading() {
        let claude: ClaudeCode =
            serde_json::from_value(serde_json::json!({"base_command_override": "false"})).unwrap();

        let patches: Vec<serde_json::Value> = claude
            .discover_options(None, None)
            .await
            .unwrap()
            .map(|patch| serde_json::to_value(patch).unwrap())
            .collect()
            .await;

        assert!(
            !patches[0][0]["value"]["model_selector"]["models"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // `false` exits before answering, so discovery completes with empty
        // catalogs: the final replace must still clear every loading flag.
        let last = patches.last().unwrap();
        assert_eq!(last[0]["path"], "/options");
        for flag in ["loading_models", "loading_agents", "loading_slash_commands"] {
            assert_eq!(last[0]["value"][flag], false, "{flag}");
        }
    }

    #[tokio::test]
    async fn concurrent_discovery_shares_one_probe() {
        // A fake CLI that logs each launch, answers the initialize request
        // with one model, then lingers: six concurrent cold discoveries for
        // the same key must launch it once and all see that model.
        const INIT_RESPONSE: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r","response":{"models":[{"value":"fake-model"}]}}}"#;
        let dir = std::env::temp_dir();
        let id = uuid::Uuid::new_v4();
        let marker = dir.join(format!("vk-probe-{id}.log"));
        let script = dir.join(format!("vk-probe-{id}.sh"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho probe >> \"{}\"\nprintf '%s\\n' '{INIT_RESPONSE}'\nsleep 1\n",
                marker.display()
            ),
        )
        .unwrap();
        let claude: ClaudeCode = serde_json::from_value(serde_json::json!({
            "base_command_override": format!("sh {}", script.display())
        }))
        .unwrap();

        let runs = (0..6).map(|_| {
            let claude = claude.clone();
            async move {
                claude
                    .discover_options(None, None)
                    .await
                    .unwrap()
                    .map(|patch| serde_json::to_value(patch).unwrap())
                    .collect::<Vec<_>>()
                    .await
            }
        });
        let results = futures::future::join_all(runs).await;

        let probes = std::fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .count();
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_file(&script);
        assert_eq!(
            probes, 1,
            "concurrent callers must share a single CLI probe"
        );
        for patches in &results {
            let last = patches.last().unwrap();
            assert_eq!(last[0]["path"], "/options");
            assert_eq!(
                last[0]["value"]["model_selector"]["models"][0]["id"],
                "fake-model"
            );
        }
    }

    #[tokio::test]
    async fn fresh_cache_short_circuits_discovery() {
        use crate::{
            executor_discovery::ExecutorConfigCacheKey,
            executors::{BaseCodingAgent, utils::executor_options_cache},
        };

        // `false` would fail the probe instantly; with a fresh cache entry the
        // probe never runs and the cached catalog is served as-is.
        let claude: ClaudeCode = serde_json::from_value(
            serde_json::json!({"base_command_override": "false --fresh-cache-test"}),
        )
        .unwrap();
        let key = ExecutorConfigCacheKey::new(
            None,
            claude.compute_cmd_key(),
            BaseCodingAgent::ClaudeCode,
        );
        let mut cached = default_discovered_options(false);
        cached.model_selector.models[0].id = "cached-model".to_string();
        executor_options_cache().put(key, cached);

        let patches: Vec<serde_json::Value> = claude
            .discover_options(None, None)
            .await
            .unwrap()
            .map(|patch| serde_json::to_value(patch).unwrap())
            .collect()
            .await;

        let last = patches.last().unwrap();
        assert_eq!(last[0]["path"], "/options");
        assert_eq!(
            last[0]["value"]["model_selector"]["models"][0]["id"],
            "cached-model"
        );
        assert_eq!(last[0]["value"]["loading_models"], false);
        assert!(last[0]["value"]["error"].is_null(), "probe must not run");
    }

    fn patches_to_entries(patches: &[json_patch::Patch]) -> Vec<NormalizedEntry> {
        patches
            .iter()
            .filter_map(|patch| extract_normalized_entry_from_patch(patch).map(|(_, entry)| entry))
            .collect()
    }

    fn normalize_helper(
        processor: &mut ClaudeLogProcessor,
        json: &ClaudeJson,
        worktree: &str,
    ) -> Vec<NormalizedEntry> {
        let provider = EntryIndexProvider::test_new();
        let patches = processor.normalize_entries(json, worktree, &provider);
        patches_to_entries(&patches)
    }

    fn normalize(json: &ClaudeJson, worktree: &str) -> Vec<NormalizedEntry> {
        let mut processor = ClaudeLogProcessor::new();
        normalize_helper(&mut processor, json, worktree)
    }

    #[test]
    fn test_claude_json_parsing() {
        let system_json =
            r#"{"type":"system","subtype":"init","session_id":"abc123","model":"claude-sonnet-4"}"#;
        let parsed: ClaudeJson = serde_json::from_str(system_json).unwrap();

        // System messages no longer extract session_id
        assert_eq!(ClaudeLogProcessor::extract_session_id(&parsed), None);

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 0);

        let assistant_json = r#"
        {"type":"assistant","message":{"type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Hi! I'm Claude Code."}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_json).unwrap();
        let entries = normalize(&parsed, "");

        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::SystemMessage
        ));
        assert_eq!(
            entries[0].content,
            "System initialized with model: claude-sonnet-4-20250514"
        );
    }

    #[test]
    fn internal_cli_events_are_hidden_but_meaningful_statuses_remain() {
        for subtype in [
            "hook_started",
            "hook_progress",
            "hook_response",
            "background_tasks_changed",
            "task_updated",
            "notification",
        ] {
            let parsed: ClaudeJson = serde_json::from_value(serde_json::json!({
                "type": "system",
                "subtype": subtype,
            }))
            .unwrap();
            assert!(
                normalize(&parsed, "").is_empty(),
                "{subtype} must be hidden"
            );
        }

        let requesting: ClaudeJson = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "status",
            "status": "requesting",
        }))
        .unwrap();
        assert!(normalize(&requesting, "").is_empty());

        let tool_progress: ClaudeJson = serde_json::from_value(serde_json::json!({
            "type": "tool_progress",
            "tool_use_id": "tool_1",
            "tool_name": "Bash",
            "parent_tool_use_id": null,
            "elapsed_time_seconds": 30,
            "uuid": "message_1",
            "session_id": "session_1",
        }))
        .unwrap();
        assert!(matches!(&tool_progress, ClaudeJson::ToolProgress { .. }));
        assert!(normalize(&tool_progress, "").is_empty());

        let unknown: ClaudeJson = serde_json::from_value(serde_json::json!({
            "type": "future_event",
            "payload": {"value": 1},
        }))
        .unwrap();
        assert!(matches!(&unknown, ClaudeJson::Unknown { .. }));
        assert!(normalize(&unknown, "").is_empty());

        let compacting: ClaudeJson = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "status",
            "status": "compacting",
        }))
        .unwrap();
        let entries = normalize(&compacting, "");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "compacting");

        let compact_boundary: ClaudeJson = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "compact_boundary",
            "uuid": "message_2",
            "session_id": "session_1",
            "compact_metadata": {
                "trigger": "auto",
                "pre_tokens": 120000,
            },
        }))
        .unwrap();
        let entries = normalize(&compact_boundary, "");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Context compacted");

        let stop_hook_feedback: ClaudeJson = serde_json::from_value(serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "Stop hook feedback: Finish the requested verification",
                }],
            },
            "isSynthetic": true,
        }))
        .unwrap();
        let entries = normalize(&stop_hook_feedback, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::SystemMessage
        ));
        assert_eq!(
            entries[0].content,
            "Stop hook feedback: Finish the requested verification"
        );
    }

    #[test]
    fn test_initial_context_window_for_model() {
        // Fable / Mythos default to a 1M context window (no opt-in variant).
        assert_eq!(
            initial_context_window_for_model("claude-fable-5"),
            1_000_000
        );
        assert_eq!(initial_context_window_for_model("fable"), 1_000_000);
        assert_eq!(
            initial_context_window_for_model("claude-mythos-5"),
            1_000_000
        );
        // An explicit `[1m]` suffix (e.g. from an env pin) still forces 1M.
        assert_eq!(initial_context_window_for_model("opus[1m]"), 1_000_000);
        // Current-gen Opus (4.7+) / Sonnet 5 and the bare aliases run at 1M by
        // default — the init message reports the resolved full id.
        assert_eq!(initial_context_window_for_model("opus"), 1_000_000);
        assert_eq!(initial_context_window_for_model("sonnet"), 1_000_000);
        assert_eq!(
            initial_context_window_for_model("claude-opus-4-8"),
            1_000_000
        );
        // `claude-opus-5` also prefix-matches Opus 5.5, which the CLI reports
        // without a `[1m]` suffix when the bare `opus` alias is used.
        assert_eq!(
            initial_context_window_for_model("claude-opus-5-5"),
            1_000_000
        );
        assert_eq!(
            initial_context_window_for_model("claude-sonnet-5"),
            1_000_000
        );
        // Older Opus (≤4.6) and everything else fall back to the 200K default
        // (result message corrects it).
        assert_eq!(
            initial_context_window_for_model("claude-opus-4-5"),
            DEFAULT_CLAUDE_CONTEXT_WINDOW
        );
        assert_eq!(
            initial_context_window_for_model("claude-haiku-4-5"),
            DEFAULT_CLAUDE_CONTEXT_WINDOW
        );
    }

    #[test]
    fn test_assistant_message_parsing() {
        let assistant_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello world"}]},"session_id":"abc123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[0].content, "Hello world");
    }

    #[test]
    fn test_unknown_content_block_does_not_drop_assistant_message() {
        let assistant_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"future_block","data":"ignored"},{"type":"text","text":"Still visible"}]},"session_id":"abc123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[0].content, "Still visible");
    }

    #[test]
    fn test_result_message_emits_final_text_if_not_seen() {
        let result_json = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":6059,"result":"Final result"}"#;
        let parsed: ClaudeJson = serde_json::from_str(result_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[0].content, "Final result");
    }

    /// Feed a full stream-json sequence through ONE processor sharing ONE index
    /// provider, then count distinct entry indices that end up holding the given
    /// assistant text. >1 means the final message was rendered more than once.
    fn count_assistant_entries_with(lines: &[&str], text: &str) -> usize {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        let mut final_by_index: std::collections::BTreeMap<usize, NormalizedEntry> =
            Default::default();
        for line in lines {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            let patches = processor.normalize_entries(&parsed, "", &provider);
            for patch in &patches {
                if let Some((idx, entry)) = extract_normalized_entry_from_patch(patch) {
                    final_by_index.insert(idx, entry);
                }
            }
        }
        final_by_index
            .values()
            .filter(|e| {
                matches!(e.entry_type, NormalizedEntryType::AssistantMessage) && e.content == text
            })
            .count()
    }

    const MSG_START: &str = r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[]}}}"#;
    const CB_START: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#;
    const CB_DELTA_1: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello "}}}"#;
    const CB_DELTA_2: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"world"}}}"#;
    const CB_STOP: &str =
        r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#;
    const MSG_STOP: &str = r#"{"type":"stream_event","event":{"type":"message_stop"}}"#;
    const ASSISTANT_FULL: &str = r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"Hello world"}]}}"#;
    const RESULT_SUCCESS: &str =
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello world"}"#;

    #[tokio::test]
    async fn subagent_output_isolated_from_parent_stream_and_resume_ids() {
        use workspace_utils::log_msg::LogMsg;

        let store = Arc::new(MsgStore::new_for_replay());
        for line in [MSG_START, CB_START, CB_DELTA_1] {
            store.push_stdout(format!("{line}\n"));
        }
        let mut child_lines = Vec::new();
        for line in [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_STOP,
            MSG_STOP,
            ASSISTANT_FULL,
            RESULT_SUCCESS,
        ] {
            let mut json: serde_json::Value = serde_json::from_str(
                &line
                    .replace("msg_1", "child-message")
                    .replace("Hello", "Child"),
            )
            .unwrap();
            json["parent_tool_use_id"] = serde_json::json!("agent-tool");
            json["session_id"] = serde_json::json!("child-session");
            json["uuid"] = serde_json::json!("child-uuid");
            child_lines.push(json.to_string());
            store.push_stdout(format!("{json}\n"));
        }
        for line in [CB_DELTA_2, ASSISTANT_FULL, MSG_STOP] {
            let mut json: serde_json::Value = serde_json::from_str(line).unwrap();
            json["parent_tool_use_id"] = serde_json::Value::Null;
            json["session_id"] = serde_json::json!("parent-session");
            json["uuid"] = serde_json::json!("parent-uuid");
            store.push_stdout(format!("{json}\n"));
        }
        // A late child final message must not replace the parent's resume UUID.
        store.push_stdout(format!("{}\n", child_lines[5]));
        // Child user events must not clear the pending parent resume UUID either.
        store.push_stdout(format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "parent_tool_use_id": "agent-tool", "uuid": "child-user",
                "message": {"role": "user", "content": "Child prompt"}
            })
        ));
        store.push_stdout(format!("{RESULT_SUCCESS}\n"));
        store.push_finished();
        // Assert over the broadcast, which is exactly what a subscriber can
        // observe: a held replace that `ThrottledMsgStore` supersedes before
        // sending never reaches anyone, so only what is actually broadcast
        // can leak.
        let mut live = store.get_receiver();
        ClaudeLogProcessor::process_logs(
            store.clone(),
            Path::new("/tmp"),
            EntryIndexProvider::default(),
            HistoryStrategy::Default,
        )
        .await
        .unwrap();
        let entries = store
            .get_replay_patches()
            .into_iter()
            .flatten()
            .filter_map(|patch| extract_normalized_entry_from_patch(&patch))
            .collect::<BTreeMap<_, _>>();
        let assistant_messages = entries
            .values()
            .filter(|entry| matches!(entry.entry_type, NormalizedEntryType::AssistantMessage))
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(assistant_messages, ["Hello world"]);
        assert!(
            !entries
                .values()
                .any(|entry| entry.content.contains("Child"))
        );
        // No intermediate patch may briefly expose child text before replacement.
        loop {
            match live.try_recv() {
                Ok(LogMsg::JsonPatch(patch)) => {
                    if let Some((_, entry)) = extract_normalized_entry_from_patch(&patch) {
                        assert!(
                            !entry.content.contains("Child"),
                            "intermediate patch leaked child text: {}",
                            entry.content
                        );
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                    panic!("dropped {n} patches before they could be checked")
                }
            }
        }
        let ids = store
            .get_history()
            .into_iter()
            .filter_map(|msg| match msg {
                LogMsg::SessionId(id) | LogMsg::MessageId(id) => Some(id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["parent-session", "parent-uuid"]);
        let transcript = task_output_to_entries(&child_lines.join("\n"), "/tmp");
        assert!(transcript.iter().any(|entry| matches!(
            entry.entry_type,
            NormalizedEntryType::AssistantMessage
        ) && entry.content == "Child world"));
    }

    // Extended-thinking stream: a `thinking` block is streamed at content index 0,
    // then the visible `text` block at content index 1. Mirrors the real Opus 4.8
    // (1m) logs where the final `assistant` message OMITS the thinking block.
    const CB_START_THINK_0: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}"#;
    const CB_DELTA_THINK_0: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"pondering...","estimated_tokens":196}}}"#;
    const CB_STOP_THINK_0: &str =
        r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#;
    const CB_START_TEXT_1: &str = r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}}"#;
    const CB_DELTA_TEXT_1A: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hello "}}}"#;
    const CB_DELTA_TEXT_1B: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"world"}}}"#;
    const CB_STOP_TEXT_1: &str =
        r#"{"type":"stream_event","event":{"type":"content_block_stop","index":1}}"#;

    /// Correct ordering observed on Claude Code 2.1.170: the full `assistant`
    /// message arrives BEFORE `message_stop`, so the streaming entry index is
    /// reused (replace) and the response is rendered exactly once.
    #[test]
    fn test_streaming_dedup_assistant_before_message_stop() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            CB_STOP,
            ASSISTANT_FULL,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "assistant message should be rendered exactly once when assistant precedes message_stop"
        );
    }

    /// Regression: when `message_stop` arrives BEFORE the full `assistant`
    /// message (ordering seen on some Claude Code versions), MessageStop removes
    /// the streaming state, so the `assistant` handler can no longer reuse the
    /// streamed entry index and emits the SAME text at a new index -> the whole
    /// response is shown twice. Must stay at 1.
    #[test]
    fn test_streaming_dedup_message_stop_before_assistant() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            CB_STOP,
            MSG_STOP,
            ASSISTANT_FULL,
            RESULT_SUCCESS,
        ];
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "DUPLICATION: assistant message rendered more than once when message_stop precedes assistant"
        );
    }

    /// Regression for the real-world duplication on Opus 4.8 (1m) extended-thinking
    /// streams: a `thinking` block streams at content index 0 and the visible `text`
    /// block at content index 1, but the final non-partial `assistant` message OMITS
    /// the thinking block — so the text item sits at array position 0. Dedup matched
    /// streamed entries to final items by ABSOLUTE position, so the final text
    /// (position 0) reused the THINKING entry's index (replace) and the streamed text
    /// entry (index 1) was left behind -> the response renders twice. The `assistant`
    /// message also arrives BEFORE content_block_stop/message_stop, exactly as in the
    /// captured logs. Must stay at 1.
    #[test]
    fn test_streaming_dedup_thinking_omitted_from_final_assistant() {
        let lines = [
            MSG_START,
            CB_START_THINK_0,
            CB_DELTA_THINK_0,
            CB_STOP_THINK_0,
            CB_START_TEXT_1,
            CB_DELTA_TEXT_1A,
            CB_DELTA_TEXT_1B,
            ASSISTANT_FULL,
            CB_STOP_TEXT_1,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "DUPLICATION: thinking at index 0 shifts the final text to position 0; positional dedup reused the thinking entry and left the streamed text behind -> response rendered twice"
        );
    }

    /// The same thinking-then-text stream, but the thinking entry must survive as a
    /// distinct Thinking entry (it must NOT be clobbered into a second copy of the
    /// text). Guards the secondary symptom of the positional-dedup bug.
    #[test]
    fn test_streaming_thinking_entry_preserved_when_text_finalized() {
        let lines = [
            MSG_START,
            CB_START_THINK_0,
            CB_DELTA_THINK_0,
            CB_STOP_THINK_0,
            CB_START_TEXT_1,
            CB_DELTA_TEXT_1A,
            CB_DELTA_TEXT_1B,
            ASSISTANT_FULL,
            CB_STOP_TEXT_1,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        let processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        let mut final_by_index: std::collections::BTreeMap<usize, NormalizedEntry> =
            Default::default();
        let mut processor = processor;
        for line in lines {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            let patches = processor.normalize_entries(&parsed, "", &provider);
            for patch in &patches {
                if let Some((idx, entry)) = extract_normalized_entry_from_patch(patch) {
                    final_by_index.insert(idx, entry);
                }
            }
        }
        let thinking_entries = final_by_index
            .values()
            .filter(|e| matches!(e.entry_type, NormalizedEntryType::Thinking))
            .count();
        assert_eq!(
            thinking_entries, 1,
            "the streamed thinking entry must survive instead of being overwritten by the final text"
        );
    }

    /// A message whose final `assistant` omitted its thinking block leaves that
    /// entry unmatched. The next message must still reuse its own streamed
    /// entry when its `assistant` id does not match, so the earlier state may
    /// not linger as a second pending candidate.
    #[test]
    fn test_partially_matched_message_does_not_block_next_fallback() {
        const MSG_START_2: &str = r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_2","role":"assistant","content":[]}}}"#;
        const CB_DELTA_SECOND: &str = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"second"}}}"#;
        const ASSISTANT_OTHER_ID: &str = r#"{"type":"assistant","message":{"id":"msg_other","role":"assistant","content":[{"type":"text","text":"second"}]}}"#;
        let lines = [
            MSG_START,
            CB_START_THINK_0,
            CB_DELTA_THINK_0,
            CB_STOP_THINK_0,
            CB_START_TEXT_1,
            CB_DELTA_TEXT_1A,
            CB_DELTA_TEXT_1B,
            ASSISTANT_FULL,
            CB_STOP_TEXT_1,
            MSG_STOP,
            MSG_START_2,
            CB_START,
            CB_DELTA_SECOND,
            ASSISTANT_OTHER_ID,
            CB_STOP,
            MSG_STOP,
        ];
        assert_eq!(count_assistant_entries_with(&lines, "second"), 1);
        assert_eq!(count_assistant_entries_with(&lines, "Hello world"), 1);
    }

    /// The final `assistant` event's own timestamp dates the message entry,
    /// so a replayed log keeps when the message was written.
    #[test]
    fn test_assistant_entry_carries_event_timestamp() {
        const ASSISTANT_DATED: &str = r#"{"type":"assistant","timestamp":"2026-10-14T02:10:51.995Z","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"Hello world"}]}}"#;
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        let mut last = None;
        for line in [MSG_START, CB_START, CB_DELTA_1, ASSISTANT_DATED, MSG_STOP] {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            for patch in &processor.normalize_entries(&parsed, "", &provider) {
                if let Some((_, entry)) = extract_normalized_entry_from_patch(patch)
                    && matches!(entry.entry_type, NormalizedEntryType::AssistantMessage)
                {
                    last = Some(entry);
                }
            }
        }
        let entry = last.unwrap();
        assert_eq!(entry.content, "Hello world");
        assert_eq!(entry.timestamp.as_deref(), Some("2026-10-14T02:10:51.995Z"));
    }

    /// Claude Code 2.1.29x sends one `assistant` event per finished content
    /// block: `[thinking]` right after the thinking block, then `[text]` after
    /// the text. The first event must not drop the streaming state, or every
    /// later text delta is discarded and the reply only appears at the end.
    #[test]
    fn test_per_block_assistant_events_keep_text_streaming() {
        const ASSISTANT_THINKING_ONLY: &str = r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"thinking","thinking":"pondering..."}]}}"#;
        let lines = [
            MSG_START,
            CB_START_THINK_0,
            CB_DELTA_THINK_0,
            ASSISTANT_THINKING_ONLY,
            CB_STOP_THINK_0,
            CB_START_TEXT_1,
            CB_DELTA_TEXT_1A,
            CB_DELTA_TEXT_1B,
            ASSISTANT_FULL,
            CB_STOP_TEXT_1,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        let mut final_by_index: std::collections::BTreeMap<usize, NormalizedEntry> =
            Default::default();
        let mut streamed_partial = false;
        for line in lines {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            for patch in &processor.normalize_entries(&parsed, "", &provider) {
                if let Some((idx, entry)) = extract_normalized_entry_from_patch(patch) {
                    if matches!(entry.entry_type, NormalizedEntryType::AssistantMessage)
                        && entry.content == "Hello "
                    {
                        streamed_partial = true;
                    }
                    final_by_index.insert(idx, entry);
                }
            }
        }
        assert!(
            streamed_partial,
            "text deltas after the thinking event must stream"
        );
        let texts = final_by_index
            .values()
            .filter(|e| matches!(e.entry_type, NormalizedEntryType::AssistantMessage))
            .map(|e| e.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(texts, ["Hello world"], "rendered exactly once");
        assert_eq!(
            final_by_index
                .values()
                .filter(|e| matches!(e.entry_type, NormalizedEntryType::Thinking))
                .count(),
            1
        );
        assert!(
            processor.streaming_messages.is_empty(),
            "state dropped once the message is done"
        );
    }

    // ===================================================================
    // EXPERIMENTS for log [3]: no thinking, text streamed at index 0, the
    // full `assistant` message arriving BEFORE content_block_stop. Goal:
    // find empirically which orderings/ids actually duplicate the response.
    // ===================================================================

    /// Count ALL assistant-message entries regardless of their text, so an
    /// extra copy with even slightly different content still shows up.
    fn count_all_assistant_entries(lines: &[&str]) -> usize {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        let mut final_by_index: std::collections::BTreeMap<usize, NormalizedEntry> =
            Default::default();
        for line in lines {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            let patches = processor.normalize_entries(&parsed, "", &provider);
            for patch in &patches {
                if let Some((idx, entry)) = extract_normalized_entry_from_patch(patch) {
                    final_by_index.insert(idx, entry);
                }
            }
        }
        final_by_index
            .values()
            .filter(|e| matches!(e.entry_type, NormalizedEntryType::AssistantMessage))
            .count()
    }

    const ASSISTANT_DIFF_ID: &str = r#"{"type":"assistant","message":{"id":"msg_2","role":"assistant","content":[{"type":"text","text":"Hello world"}]}}"#;
    const ASSISTANT_NO_ID: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello world"}]}}"#;
    const ASSISTANT_THINKING_ONLY: &str = r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"thinking","thinking":"pondering..."}]}}"#;
    const RESULT_ERROR: &str = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"the run failed"}"#;
    const MSG_DELTA_END: &str = r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":839}}}"#;
    const RESULT_TRAILING_NL: &str =
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello world\n"}"#;
    // The `result` field corrupted with U+FFFD replacement chars (a multi-byte
    // UTF-8 char split across a stdout read chunk), exactly as captured in the
    // real failing run (workspace b85a633f, execution 11669d74): "wo" -> "w��".
    const RESULT_CORRUPTED: &str =
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Hell� �orld"}"#;

    /// EXP-1: exact log [3] event order (assistant BEFORE content_block_stop,
    /// text at index 0, no thinking, message_delta + result tail). Baseline.
    #[test]
    fn exp1_log3_exact_order() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            ASSISTANT_FULL,
            CB_STOP,
            MSG_DELTA_END,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        let by_text = count_assistant_entries_with(&lines, "Hello world");
        let total = count_all_assistant_entries(&lines);
        assert_eq!(by_text, 1, "EXP-1 by_text count (expect 1)");
        assert_eq!(total, 1, "EXP-1 total assistant entries (expect 1)");
    }

    /// EXP-2 (FIXED): streaming message_start id != final assistant id. The id
    /// lookup misses, but the single-unconsumed-streaming-state fallback reuses
    /// the streamed entry instead of orphaning it, so the response renders once.
    #[test]
    fn exp2_streaming_id_mismatch() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            CB_STOP,
            ASSISTANT_DIFF_ID,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        let total = count_all_assistant_entries(&lines);
        assert_eq!(total, 1, "EXP-2 total assistant entries (id mismatch)");
    }

    /// EXP-3 (FIXED): final assistant message has NO id at all, so the id lookup
    /// can never match. The single-unconsumed-streaming-state fallback reuses the
    /// streamed entry, so the response renders once. (Not log [3]'s cause — its
    /// assistant message DID carry an id — but a real fragility now guarded.)
    #[test]
    fn exp3_assistant_without_id() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            CB_STOP,
            ASSISTANT_NO_ID,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        let total = count_all_assistant_entries(&lines);
        assert_eq!(total, 1, "EXP-3 total assistant entries (assistant no id)");
    }

    /// EXP-4 (CONFIRMED root cause of log [3], now FIXED): result text differs
    /// from the streamed/assistant text (here a trailing newline), so the old
    /// `last_assistant_message.contains(result)` guard failed and the Result
    /// handler appended a SECOND assistant bubble. The fix skips the result
    /// fallback whenever an assistant message was already streamed.
    #[test]
    fn exp4_result_text_trailing_newline_mismatch() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            ASSISTANT_FULL,
            CB_STOP,
            MSG_DELTA_END,
            MSG_STOP,
            RESULT_TRAILING_NL,
        ];
        let total = count_all_assistant_entries(&lines);
        assert_eq!(
            total, 1,
            "EXP-4 total assistant entries (result trailing newline)"
        );
    }

    /// EXP-5: NO message_start before the deltas (streaming_message_id never
    /// set). Deltas are dropped; only the final assistant message renders.
    #[test]
    fn exp5_no_message_start() {
        let lines = [
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            ASSISTANT_FULL,
            CB_STOP,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        let total = count_all_assistant_entries(&lines);
        assert_eq!(total, 1, "EXP-5 total assistant entries (no message_start)");
    }

    /// CONFIRMED production reproduction (workspace b85a633f / execution
    /// 11669d74, captured live via the normalized-logs WS): the streamed
    /// assistant message was CLEAN, but the `result` field arrived corrupted with
    /// U+FFFD replacement chars (a multi-byte UTF-8 char split across a stdout
    /// read chunk). The old Result-handler guard `!last_assistant_message
    /// .contains(result)` then fired and re-emitted the whole response as a
    /// second, corrupted bubble (`entry_type` metadata = "result"). The fix skips
    /// the result fallback once any assistant message has been streamed.
    #[test]
    fn test_result_fallback_skipped_after_streamed_assistant_even_if_corrupted() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            ASSISTANT_FULL,
            CB_STOP,
            MSG_DELTA_END,
            MSG_STOP,
            RESULT_CORRUPTED,
        ];
        // Exactly one assistant bubble — the corrupted result must NOT be added.
        assert_eq!(
            count_all_assistant_entries(&lines),
            1,
            "DUPLICATION: corrupted result text re-emitted the response as a second bubble"
        );
        // And the survivor is the CLEAN streamed message, not the corrupted result.
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "the surviving entry must be the clean streamed assistant message"
        );
    }

    /// The background-task drain's result (`origin.kind == "task-notification"`,
    /// empty text) precedes the prompt's turn on a `--resume` with orphaned
    /// tasks. It is not an answer: no empty bubble before, and no duplicate
    /// after, the streamed message.
    #[test]
    fn test_task_notification_result_before_the_turn_adds_no_bubble() {
        const NOTIFICATION_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":0,"result":"","origin":{"kind":"task-notification"}}"#;
        let lines = [
            NOTIFICATION_RESULT,
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            ASSISTANT_FULL,
            CB_STOP,
            MSG_STOP,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello world","terminal_reason":"completed"}"#,
        ];
        assert_eq!(count_all_assistant_entries(&lines), 1);
        assert_eq!(count_assistant_entries_with(&lines, "Hello world"), 1);
    }

    /// Contract lock: once an assistant message has been streamed, the Result
    /// fallback must NEVER add a second bubble — no matter how the `result` text
    /// differs from the streamed text (identical, whitespace, superset, U+FFFD
    /// corruption, empty). Covers the whole mismatch space in one place.
    #[test]
    fn test_result_fallback_never_duplicates_streamed_assistant() {
        let result_variants: [(&str, &str); 6] = [
            (
                "identical",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello world"}"#,
            ),
            (
                "trailing newline",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello world\n"}"#,
            ),
            (
                "leading space",
                r#"{"type":"result","subtype":"success","is_error":false,"result":" Hello world"}"#,
            ),
            (
                "superset",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello world, all done."}"#,
            ),
            (
                "U+FFFD corrupted",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Hell� �orld"}"#,
            ),
            (
                "empty",
                r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#,
            ),
        ];
        for (name, result_line) in result_variants {
            let lines = [
                MSG_START,
                CB_START,
                CB_DELTA_1,
                CB_DELTA_2,
                ASSISTANT_FULL,
                CB_STOP,
                MSG_STOP,
                result_line,
            ];
            assert_eq!(
                count_all_assistant_entries(&lines),
                1,
                "result variant `{name}` must not add a second assistant bubble"
            );
            assert_eq!(
                count_assistant_entries_with(&lines, "Hello world"),
                1,
                "result variant `{name}`: the clean streamed message must survive"
            );
        }
    }

    /// Guard against OVER-suppression: a `thinking` block does NOT count as an
    /// assistant message (it never sets `last_assistant_message`), so when no
    /// text was streamed the Result fallback MUST still surface the final answer.
    #[test]
    fn test_result_fallback_fires_when_only_thinking_streamed() {
        let lines = [
            MSG_START,
            CB_START_THINK_0,
            CB_DELTA_THINK_0,
            CB_STOP_THINK_0,
            ASSISTANT_THINKING_ONLY,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "fallback must fire (surface the result) when only thinking was streamed"
        );
    }

    /// Composition of the thinking-omission fix (variant 2) and the result-
    /// fallback fix (variant 3): thinking@0 + text@1 streamed, the final
    /// `assistant` omits thinking, then `result` echoes the text. Must render the
    /// assistant text EXACTLY ONCE — neither the positional shift nor the result
    /// fallback may add a copy (no duplication, no triplication).
    #[test]
    fn test_thinking_then_text_then_result_renders_text_once() {
        let lines = [
            MSG_START,
            CB_START_THINK_0,
            CB_DELTA_THINK_0,
            CB_STOP_THINK_0,
            CB_START_TEXT_1,
            CB_DELTA_TEXT_1A,
            CB_DELTA_TEXT_1B,
            ASSISTANT_FULL,
            CB_STOP_TEXT_1,
            MSG_STOP,
            RESULT_SUCCESS,
        ];
        assert_eq!(
            count_all_assistant_entries(&lines),
            1,
            "exactly one assistant bubble across thinking-shift + result fallback"
        );
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "the single assistant bubble is the final text"
        );
    }

    /// An error `result` (is_error, non-success subtype) after a streamed
    /// assistant must neither duplicate nor replace the assistant bubble.
    #[test]
    fn test_error_result_after_streamed_assistant_adds_no_assistant_bubble() {
        let lines = [
            MSG_START,
            CB_START,
            CB_DELTA_1,
            CB_DELTA_2,
            ASSISTANT_FULL,
            CB_STOP,
            MSG_STOP,
            RESULT_ERROR,
        ];
        assert_eq!(
            count_all_assistant_entries(&lines),
            1,
            "error result must not add an assistant bubble"
        );
        assert_eq!(
            count_assistant_entries_with(&lines, "Hello world"),
            1,
            "the streamed assistant message is preserved unchanged"
        );
    }

    #[test]
    fn test_thinking_content() {
        let thinking_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Let me think about this..."}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(thinking_json).unwrap();

        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::Thinking
        ));
        assert_eq!(entries[0].content, "Let me think about this...");
    }

    #[test]
    fn test_todo_tool_empty_list() {
        // Test TodoWrite with empty todo list
        let empty_data = ClaudeToolData::TodoWrite { todos: vec![] };

        let action_type =
            ClaudeLogProcessor::extract_action_type(&empty_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &empty_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "TODO list updated");
    }

    #[test]
    fn test_glob_tool_content_extraction() {
        // Test Glob with pattern and path
        let glob_data = ClaudeToolData::Glob {
            pattern: "**/*.ts".to_string(),
            path: Some("/tmp/test-worktree/src".to_string()),
            limit: None,
        };

        let action_type = ClaudeLogProcessor::extract_action_type(&glob_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &glob_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "**/*.ts");
    }

    #[test]
    fn test_glob_tool_pattern_only() {
        // Test Glob with pattern only
        let glob_data = ClaudeToolData::Glob {
            pattern: "*.js".to_string(),
            path: None,
            limit: None,
        };

        let action_type = ClaudeLogProcessor::extract_action_type(&glob_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &glob_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "*.js");
    }

    #[test]
    fn test_ls_tool_content_extraction() {
        // Test LS with path
        let ls_data = ClaudeToolData::LS {
            path: "/tmp/test-worktree/components".to_string(),
        };

        let action_type = ClaudeLogProcessor::extract_action_type(&ls_data, "/tmp/test-worktree");
        let result = ClaudeLogProcessor::generate_concise_content(
            &ls_data,
            &action_type,
            "/tmp/test-worktree",
        );

        assert_eq!(result, "List directory: components");
    }

    #[test]
    fn test_path_relative_conversion() {
        // Test with relative path (should remain unchanged)
        let relative_result = make_path_relative("src/main.rs", "/tmp/test-worktree");
        assert_eq!(relative_result, "src/main.rs");

        // Test with absolute path (should become relative if possible)
        let test_worktree = "/tmp/test-worktree";
        let absolute_path = format!("{test_worktree}/src/main.rs");
        let absolute_result = make_path_relative(&absolute_path, test_worktree);
        assert_eq!(absolute_result, "src/main.rs");
    }

    #[tokio::test]
    async fn test_streaming_patch_generation() {
        use std::sync::Arc;

        use workspace_utils::msg_store::MsgStore;

        let executor = ClaudeCode {
            claude_code_router: Some(false),
            plan: None,
            approvals: None,
            dont_ask: None,
            model: None,
            effort: None,
            agent: None,
            append_prompt: AppendPrompt::default(),
            dangerously_skip_permissions: None,
            cmd: crate::command::CmdOverrides {
                base_command_override: None,
                additional_params: None,
                env: None,
            },
            approvals_service: None,
            disable_api_key: None,
            auto_resume_on_limit: None,
        };
        let msg_store = Arc::new(MsgStore::new());
        let current_dir = std::path::PathBuf::from("/tmp/test-worktree");

        // Push some test messages
        msg_store.push_stdout(
            r#"{"type":"system","subtype":"init","session_id":"test123"}"#.to_string(),
        );
        msg_store.push_stdout(r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}]}}"#.to_string());
        msg_store.push_finished();

        // Start normalization (this spawns async task)
        executor.normalize_logs(msg_store.clone(), &current_dir);

        // Give some time for async processing
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Check that the history now contains patch messages
        let history = msg_store.get_history();
        let patch_count = history
            .iter()
            .filter(|msg| matches!(msg, workspace_utils::log_msg::LogMsg::JsonPatch(_)))
            .count();
        assert!(
            patch_count > 0,
            "Expected JsonPatch messages to be generated from streaming processing"
        );
    }

    #[test]
    fn test_thinking_tokens_progress_collapses_into_single_entry() {
        // Reproduces the redacted/extended-thinking stream: thinking deltas
        // carry no visible text, only a token estimate, interleaved with
        // `system thinking_tokens` progress events. The former used to leave a
        // blank thinking bubble while the latter stacked a new
        // "System: thinking_tokens" row per event.
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();

        let lines = [
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[]}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"","estimated_tokens":50}}}"#,
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":150}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"","estimated_tokens":100}}}"#,
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":250}"#,
        ];

        let mut by_index: std::collections::BTreeMap<usize, NormalizedEntry> =
            std::collections::BTreeMap::new();
        for line in lines {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
            for patch in &patches {
                if let Some((idx, entry)) = extract_normalized_entry_from_patch(patch) {
                    by_index.insert(idx, entry);
                }
            }
        }

        // The `system thinking_tokens` events must not stack system rows.
        assert!(
            !by_index
                .values()
                .any(|e| e.content.contains("thinking_tokens")),
            "thinking_tokens system events must not create system message rows"
        );

        // A single live thinking entry, updated in place, surfacing the
        // accumulated token estimate (50 + 100 = 150).
        let thinking: Vec<_> = by_index
            .values()
            .filter(|e| matches!(e.entry_type, NormalizedEntryType::Thinking))
            .collect();
        assert_eq!(thinking.len(), 1, "expected a single live thinking entry");
        assert!(
            thinking[0].content.contains("150"),
            "thinking entry should surface the accumulated token estimate, got {:?}",
            thinking[0].content
        );
    }

    #[test]
    fn test_session_id_extraction() {
        let system_json = r#"{"type":"system","session_id":"test-session-123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(system_json).unwrap();

        // System messages no longer extract session_id
        assert_eq!(ClaudeLogProcessor::extract_session_id(&parsed), None);

        let tool_use_json = r#"{"id":"t1","type":"tool_use","tool_name":"read","input":{},"session_id":"another-session"}"#;
        let parsed_tool: ClaudeJson = serde_json::from_str(tool_use_json).unwrap();

        assert_eq!(
            ClaudeLogProcessor::extract_session_id(&parsed_tool),
            Some("another-session".to_string())
        );
    }

    #[test]
    fn test_amp_tool_aliases_create_file_and_edit_file() {
        // Amp "create_file" should deserialize into Write with alias field "path"
        let assistant_with_create = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t1","name":"create_file","input":{"path":"/tmp/work/src/new.txt","content":"hello"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_with_create).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        match &entries[0].entry_type {
            NormalizedEntryType::ToolUse { action_type, .. } => match action_type {
                ActionType::FileEdit { path, .. } => assert_eq!(path, "src/new.txt"),
                other => panic!("Expected FileEdit, got {other:?}"),
            },
            other => panic!("Expected ToolUse, got {other:?}"),
        }

        // Amp "edit_file" should deserialize into Edit with aliases for path/old_str/new_str
        let assistant_with_edit = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t2","name":"edit_file","input":{"path":"/tmp/work/README.md","old_str":"foo","new_str":"bar"}}
                ]
            }
        }"#;
        let parsed_edit: ClaudeJson = serde_json::from_str(assistant_with_edit).unwrap();
        let entries = normalize(&parsed_edit, "/tmp/work");
        assert_eq!(entries.len(), 1);
        match &entries[0].entry_type {
            NormalizedEntryType::ToolUse { action_type, .. } => match action_type {
                ActionType::FileEdit { path, .. } => assert_eq!(path, "README.md"),
                other => panic!("Expected FileEdit, got {other:?}"),
            },
            other => panic!("Expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn test_amp_tool_aliases_oracle_mermaid_codebase_undo() {
        // Oracle with task
        let oracle_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t1","name":"oracle","input":{"task":"Assess project status"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(oracle_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Oracle: `Assess project status`");

        // Mermaid with code
        let mermaid_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t2","name":"mermaid","input":{"code":"graph TD; A-->B;"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(mermaid_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Mermaid diagram");

        // CodebaseSearchAgent with query
        let csa_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t3","name":"codebase_search_agent","input":{"query":"TODO markers"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(csa_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Codebase search: `TODO markers`");

        // UndoEdit shows file path when available
        let undo_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t4","name":"undo_edit","input":{"path":"README.md"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(undo_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Undo edit: `README.md`");
    }

    #[test]
    fn test_amp_bash_and_task_content() {
        // Bash with alias field cmd
        let bash_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t1","name":"bash","input":{"cmd":"echo hello"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(bash_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        // Content should display the command
        assert_eq!(entries[0].content, "echo hello");

        // Task content should include description/prompt wrapped in backticks
        let task_json = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t2","name":"task","input":{"subagent_type":"Task","prompt":"Add header to README"}}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(task_json).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Task: `Add header to README`");
    }

    #[test]
    fn test_task_description_or_prompt_backticks() {
        // When description present, use it
        let with_desc = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t3","name":"Task","input":{
                        "subagent_type":"Task",
                        "prompt":"Fallback prompt",
                        "description":"Primary description"
                    }}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(with_desc).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Task: `Primary description`");

        // When description missing, fall back to prompt
        let no_desc = r#"{
            "type":"assistant",
            "message":{
                "role":"assistant",
                "content":[
                    {"type":"tool_use","id":"t4","name":"Task","input":{
                        "subagent_type":"Task",
                        "prompt":"Only prompt"
                    }}
                ]
            }
        }"#;
        let parsed: ClaudeJson = serde_json::from_str(no_desc).unwrap();
        let entries = normalize(&parsed, "/tmp/work");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "Task: `Only prompt`");
    }

    #[test]
    fn test_tool_result_parsing_ignored() {
        let tool_result_json = r#"{"type":"tool_result","result":"File content here","is_error":false,"session_id":"test123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(tool_result_json).unwrap();

        // Test session ID extraction from ToolResult still works
        assert_eq!(
            ClaudeLogProcessor::extract_session_id(&parsed),
            Some("test123".to_string())
        );

        // ToolResult messages should be ignored (produce no entries) until proper support is added
        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn test_content_item_tool_result_ignored() {
        let assistant_with_tool_result = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_result","tool_use_id":"tool_123","content":"Operation completed","is_error":false}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(assistant_with_tool_result).unwrap();

        // ToolResult content items should be ignored (produce no entries) until proper support is added
        let entries = normalize(&parsed, "");
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn test_api_key_source_warning() {
        // Test with ANTHROPIC_API_KEY - should generate warning
        let system_with_env_key = r#"{"type":"system","subtype":"init","apiKeySource":"ANTHROPIC_API_KEY","session_id":"test123"}"#;
        let parsed: ClaudeJson = serde_json::from_str(system_with_env_key).unwrap();
        let entries = normalize(&parsed, "");

        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::ErrorMessage {
                error_type: NormalizedEntryError::Other,
            },
        ));
        assert_eq!(
            entries[0].content,
            "Claude Code + ANTHROPIC_API_KEY detected. Usage will be billed via Anthropic pay-as-you-go instead of your Claude subscription. If this is unintended, please select the `disable_api_key` checkbox in the conding-agent-configurations settings page."
        );

        // Test with managed API key source - should not generate warning
        let system_with_managed_key = r#"{"type":"system","subtype":"init","apiKeySource":"/login managed key","session_id":"test123"}"#;
        let parsed_managed: ClaudeJson = serde_json::from_str(system_with_managed_key).unwrap();
        let entries_managed = normalize(&parsed_managed, "");

        assert_eq!(entries_managed.len(), 0); // No warning for managed key

        // Test with other apiKeySource values - should not generate warning
        let system_other_key = r#"{"type":"system","subtype":"init","apiKeySource":"OTHER_KEY","session_id":"test123"}"#;
        let parsed_other: ClaudeJson = serde_json::from_str(system_other_key).unwrap();
        let entries_other = normalize(&parsed_other, "");

        assert_eq!(entries_other.len(), 0); // No warning for other keys

        // Test with missing apiKeySource - should not generate warning
        let system_no_key = r#"{"type":"system","subtype":"init","session_id":"test123"}"#;
        let parsed_no_key: ClaudeJson = serde_json::from_str(system_no_key).unwrap();
        let entries_no_key = normalize(&parsed_no_key, "");

        assert_eq!(entries_no_key.len(), 0); // No warning when field is missing
    }

    #[test]
    fn test_mixed_content_with_thinking_ignores_tool_result() {
        let complex_assistant_json = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"I need to read the file first"},{"type":"text","text":"I'll help you with that"},{"type":"tool_result","tool_use_id":"tool_789","content":"Success","is_error":false}]}}"#;
        let parsed: ClaudeJson = serde_json::from_str(complex_assistant_json).unwrap();

        let entries = normalize(&parsed, "");
        // Only thinking and text entries should be processed, tool_result ignored
        assert_eq!(entries.len(), 2);

        // Check thinking entry
        assert!(matches!(
            entries[0].entry_type,
            NormalizedEntryType::Thinking
        ));
        assert_eq!(entries[0].content, "I need to read the file first");

        // Check assistant message
        assert!(matches!(
            entries[1].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[1].content, "I'll help you with that");

        // ToolResult entry is ignored - no third entry
    }

    // 1x1 transparent PNG
    const TEST_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    fn tool_use_json(id: &str, name: &str, input: serde_json::Value) -> ClaudeJson {
        serde_json::from_value(serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]
            }
        }))
        .unwrap()
    }

    fn tool_result_json(id: &str, content: serde_json::Value) -> ClaudeJson {
        serde_json::from_value(serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": id, "content": content, "is_error": false}]
            }
        }))
        .unwrap()
    }

    fn image_block(data: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": data}
        })
    }

    #[test]
    fn test_read_image_becomes_image_view_without_duplicate_entry() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().to_str().unwrap();
        let mut processor = ClaudeLogProcessor::new();

        let tool_use = tool_use_json(
            "t1",
            "Read",
            serde_json::json!({"file_path": format!("{worktree}/shots/a.png")}),
        );
        let entries = normalize_helper(&mut processor, &tool_use, worktree);
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].entry_type,
            NormalizedEntryType::ToolUse {
                action_type: ActionType::ImageView { path },
                ..
            } if path == "shots/a.png"
        ));

        // The Read result carries the same image as base64 — it must NOT be
        // duplicated as a stored attachment entry.
        let tool_result = tool_result_json("t1", serde_json::json!([image_block(TEST_PNG_B64)]));
        let entries = normalize_helper(&mut processor, &tool_result, worktree);
        assert!(entries.iter().all(|e| !matches!(
            &e.entry_type,
            NormalizedEntryType::ToolUse {
                action_type: ActionType::ImageView { path },
                ..
            } if path.starts_with(".vibe-attachments/")
        )));
        assert!(!dir.path().join(".vibe-attachments").exists());
    }

    #[test]
    fn test_non_image_read_stays_file_read() {
        let tool_use = tool_use_json(
            "t1",
            "Read",
            serde_json::json!({"file_path": "/work/src/main.rs"}),
        );
        let entries = normalize(&tool_use, "/work");
        assert!(matches!(
            &entries[0].entry_type,
            NormalizedEntryType::ToolUse {
                action_type: ActionType::FileRead { path },
                ..
            } if path == "src/main.rs"
        ));
    }

    #[test]
    fn test_tool_result_image_block_stored_as_image_view_entry() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().to_str().unwrap();
        let mut processor = ClaudeLogProcessor::new();

        let tool_use = tool_use_json(
            "t1",
            "mcp__browser__screenshot",
            serde_json::json!({"selector": "body"}),
        );
        normalize_helper(&mut processor, &tool_use, worktree);

        let tool_result = tool_result_json(
            "t1",
            serde_json::json!([
                {"type": "text", "text": "took a screenshot"},
                image_block(TEST_PNG_B64),
            ]),
        );
        let entries = normalize_helper(&mut processor, &tool_result, worktree);

        let image_paths: Vec<&str> = entries
            .iter()
            .filter_map(|e| match &e.entry_type {
                NormalizedEntryType::ToolUse {
                    action_type: ActionType::ImageView { path },
                    ..
                } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(image_paths.len(), 1);
        let stored = image_paths[0];
        assert!(stored.starts_with(".vibe-attachments/agent-"));
        assert!(stored.ends_with(".png"));
        assert!(dir.path().join(stored).is_file());
    }

    #[test]
    fn test_read_image_outside_workspace_stores_result_image() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().to_str().unwrap();
        let mut processor = ClaudeLogProcessor::new();

        // Absolute path outside the worktree stays absolute → can't be served
        // directly, so the base64 result image must be persisted instead.
        let tool_use = tool_use_json(
            "t1",
            "Read",
            serde_json::json!({"file_path": "/elsewhere/shot.png"}),
        );
        normalize_helper(&mut processor, &tool_use, worktree);

        let tool_result = tool_result_json("t1", serde_json::json!([image_block(TEST_PNG_B64)]));
        let entries = normalize_helper(&mut processor, &tool_result, worktree);
        assert!(entries.iter().any(|e| matches!(
            &e.entry_type,
            NormalizedEntryType::ToolUse {
                action_type: ActionType::ImageView { path },
                ..
            } if path.starts_with(".vibe-attachments/agent-")
        )));
    }

    #[test]
    fn test_control_request_with_permission_suggestions() {
        let control_request_json = r#"{"type":"control_request","request_id":"f559d907-b139-475b-addd-79c05591eb99","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"./gradlew :web:testApi","timeout":300000,"description":"Run API tests"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"./gradlew :web:testApi:"}],"behavior":"allow","destination":"localSettings"}],"tool_use_id":"toolu_014PR3WXsJfiftSCbjcjEbeM"}}"#;
        let parsed: ClaudeJson = serde_json::from_str(control_request_json).unwrap();
        assert!(matches!(parsed, ClaudeJson::ControlRequest { .. }));
    }

    fn collect_rate_limit_infos(patches: &[json_patch::Patch]) -> Vec<crate::logs::RateLimitInfo> {
        patches
            .iter()
            .filter_map(extract_normalized_entry_from_patch)
            .filter_map(|(_, e)| match e.entry_type {
                NormalizedEntryType::RateLimitInfo(info) => Some(info),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn rate_limit_event_rejected_emits_entry_with_reset_time() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // resetsAt 1785751800 == 2026-08-03T10:10:00+00:00
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1785751800,"rateLimitType":"five_hour","overageStatus":"rejected"},"session_id":"s"}"#;
        let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
        let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
        let infos = collect_rate_limit_infos(&patches);
        assert_eq!(infos.len(), 1, "rejected event must surface a limit entry");
        assert!(infos[0].limit_reached);
        assert_eq!(
            infos[0].resets_at.as_deref(),
            Some("2026-08-03T10:10:00+00:00"),
            "exact reset time from the structured event must be preserved"
        );
        assert_eq!(infos[0].scope.as_deref(), Some("five_hour"));
    }

    #[test]
    fn rate_limit_event_allowed_does_not_trigger_resume() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // A routine "allowed" usage update must NOT be treated as a limit hit.
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1785751800,"rateLimitType":"five_hour","overageStatus":"allowed"},"session_id":"s"}"#;
        let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
        let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
        assert!(
            collect_rate_limit_infos(&patches).is_empty(),
            "allowed usage updates must not schedule a resume"
        );
    }

    #[test]
    fn rate_limit_event_overage_rejected_alone_does_not_trigger() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // `overageStatus` can be a static account attribute (overage billing not
        // permitted); on a routine "allowed" request it must not be read as a
        // hard limit, or every usage update would schedule a spurious resume.
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","overageStatus":"rejected","resetsAt":1785751800},"session_id":"s"}"#;
        let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
        let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
        assert!(
            collect_rate_limit_infos(&patches).is_empty(),
            "overageStatus alone must not schedule a resume"
        );
    }

    #[test]
    fn rate_limit_event_reset_snake_case_is_parsed() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // The CLI has emitted snake_case reset keys; the exact time must survive.
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resets_at":"2026-08-03T10:10:00Z","rate_limit_type":"five_hour"},"session_id":"s"}"#;
        let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
        let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
        let infos = collect_rate_limit_infos(&patches);
        assert_eq!(infos.len(), 1);
        assert_eq!(
            infos[0].resets_at.as_deref(),
            Some("2026-08-03T10:10:00Z"),
            "snake_case reset key must be honored"
        );
        assert_eq!(infos[0].scope.as_deref(), Some("five_hour"));
    }

    #[test]
    fn result_api_error_429_detected_without_matching_text() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // 429 is authoritative even when the message text matches no keyword.
        let line = r#"{"type":"result","subtype":"error","is_error":true,"api_error_status":429,"result":"request could not be completed","session_id":"s"}"#;
        let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
        let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
        let infos = collect_rate_limit_infos(&patches);
        assert_eq!(infos.len(), 1, "HTTP 429 must be detected as a rate limit");
        assert!(infos[0].limit_reached);
    }

    #[test]
    fn result_session_limit_text_detected() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // The exact phrasing the CLI uses for a 5-hour session cap.
        let line = r#"{"type":"result","subtype":"success","is_error":true,"result":"You've hit your session limit · resets 7:10pm (Asia/Seoul)","session_id":"s"}"#;
        let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
        let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
        let infos = collect_rate_limit_infos(&patches);
        assert_eq!(infos.len(), 1, "\"session limit\" text must be detected");
        assert!(infos[0].limit_reached);
    }

    #[test]
    fn structured_event_suppresses_result_fallback_dup() {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        // Real ordering: the structured event arrives, then the terminating
        // Result. Only one entry should be surfaced, and it must keep the exact
        // reset time from the event (not the time-less Result fallback).
        let event = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1785751800,"rateLimitType":"five_hour","overageStatus":"rejected"},"session_id":"s"}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"You've hit your session limit · resets 7:10pm (Asia/Seoul)","session_id":"s"}"#;
        let mut infos = Vec::new();
        for line in [event, result] {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            let patches = processor.normalize_entries(&parsed, "/tmp/work", &provider);
            infos.extend(collect_rate_limit_infos(&patches));
        }
        assert_eq!(infos.len(), 1, "must not double-report the same limit hit");
        assert_eq!(
            infos[0].resets_at.as_deref(),
            Some("2026-08-03T10:10:00+00:00")
        );
    }

    #[tokio::test]
    async fn end_to_end_session_limit_surfaces_schedulable_entry() {
        use std::sync::Arc;

        use workspace_utils::log_msg::LogMsg;

        // Drive the *real* production streaming path (raw stdout chunks ->
        // line buffering -> ClaudeJson parse -> normalize -> MsgStore patches)
        // with the exact lines captured from the live failure, then read the
        // history the exit monitor's `rate_limit_reset_hint_from_msgs` consumes.
        let msg_store = Arc::new(MsgStore::new());
        msg_store.push_stdout(
            "{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"resetsAt\":1785751800,\"rateLimitType\":\"five_hour\",\"overageStatus\":\"rejected\",\"isUsingOverage\":false},\"session_id\":\"s\"}\n"
                .to_string(),
        );
        msg_store.push_stdout(
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"api_error_status\":429,\"result\":\"You've hit your session limit \\u00b7 resets 7:10pm (Asia/Seoul)\",\"session_id\":\"s\"}\n"
                .to_string(),
        );
        msg_store.push_finished();

        // Await the handle instead of sleeping: push_finished is already in the
        // replayed history, so the task drains and exits deterministically.
        ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            std::path::Path::new("/tmp/work"),
            EntryIndexProvider::test_new(),
            HistoryStrategy::Default,
        )
        .await
        .unwrap();

        let infos: Vec<_> = msg_store
            .get_history()
            .iter()
            .filter_map(|m| match m {
                LogMsg::JsonPatch(p) => extract_normalized_entry_from_patch(p),
                _ => None,
            })
            .filter_map(|(_, e)| match e.entry_type {
                NormalizedEntryType::RateLimitInfo(info) => Some(info),
                _ => None,
            })
            .collect();

        assert_eq!(
            infos.len(),
            1,
            "the streaming path must surface exactly one schedulable limit entry"
        );
        assert!(infos[0].limit_reached);
        assert_eq!(
            infos[0].resets_at.as_deref(),
            Some("2026-08-03T10:10:00+00:00"),
            "the scheduler-visible entry must carry the exact reset time"
        );
        assert_eq!(infos[0].scope.as_deref(), Some("five_hour"));
    }

    /// Run a raw log line sequence through one processor and return the final
    /// rendered state per entry index (replace patches win, like the UI).
    fn normalize_sequence(lines: &[&str]) -> Vec<NormalizedEntry> {
        let mut processor = ClaudeLogProcessor::new();
        let provider = EntryIndexProvider::test_new();
        let mut entries = std::collections::BTreeMap::new();
        for line in lines {
            let parsed: ClaudeJson = serde_json::from_str(line).unwrap();
            for patch in processor.normalize_entries(&parsed, "", &provider) {
                if let Some((idx, entry)) = extract_normalized_entry_from_patch(&patch) {
                    entries.insert(idx, entry);
                }
            }
        }
        entries.into_values().collect()
    }

    /// Amp's resume turn clears the replayed history before adding the new
    /// prompt. `get_replay_patches` keeps one op per path, so the removals
    /// must name every index — repeating `/entries/0` only ever clears the
    /// first, leaving stale rows in the replay a viewer of the finished
    /// process rebuilds from.
    #[tokio::test]
    async fn amp_resume_reset_clears_every_entry_from_the_replay_snapshot() {
        use std::sync::Arc;

        let msg_store = Arc::new(MsgStore::new_for_replay());
        for line in [
            r#"{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"old one"}]}}"#,
            r#"{"type":"assistant","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"old two"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"new prompt"}]}}"#,
        ] {
            msg_store.push_stdout(format!("{line}\n"));
        }
        msg_store.push_finished();
        ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            Path::new("/tmp"),
            EntryIndexProvider::test_new(),
            HistoryStrategy::AmpResume,
        )
        .await
        .unwrap();

        let entries = msg_store
            .get_replay_patches()
            .into_iter()
            .flatten()
            .filter_map(|patch| extract_normalized_entry_from_patch(&patch))
            .map(|(_, entry)| entry.content)
            .collect::<Vec<_>>();
        assert_eq!(entries, ["new prompt"]);
    }

    /// A process killed mid-stream never sees `content_block_stop` or a final
    /// `assistant` message, so the held replace can only be delivered by the
    /// normalizer shutting down. The last streamed text must still be there.
    #[tokio::test]
    async fn process_end_flushes_the_held_replace_of_an_unfinished_entry() {
        use std::sync::Arc;

        let mut lines = vec![MSG_START.to_string(), CB_START.to_string()];
        for i in 0..10 {
            lines.push(format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"tok{i} "}}}}}}"#
            ));
        }

        let msg_store = Arc::new(MsgStore::new());
        for line in &lines {
            msg_store.push_stdout(format!("{line}\n"));
        }
        // No block stop, no assistant message, no result: the agent was killed.
        msg_store.push_finished();
        ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            Path::new("/tmp"),
            EntryIndexProvider::test_new(),
            HistoryStrategy::Default,
        )
        .await
        .unwrap();

        let entries = msg_store
            .get_history()
            .iter()
            .filter_map(|msg| match msg {
                workspace_utils::log_msg::LogMsg::JsonPatch(patch) => {
                    extract_normalized_entry_from_patch(patch)
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            entries.values().next().map(|entry| entry.content.as_str()),
            Some("tok0 tok1 tok2 tok3 tok4 tok5 tok6 tok7 tok8 tok9 ")
        );
    }

    /// The live path throttles streamed replaces (`ThrottledMsgStore`): the
    /// final conversation must equal the unthrottled processor's, and the
    /// patch count must be bounded by elapsed time rather than by the number
    /// of deltas (bytes then grow linearly with the streamed text).
    #[tokio::test]
    async fn throttled_streaming_keeps_final_entries_and_bounds_patch_volume() {
        use std::sync::Arc;

        use workspace_utils::log_msg::LogMsg;

        let deltas = 2_000;
        let mut lines = vec![MSG_START.to_string(), CB_START.to_string()];
        for i in 0..deltas {
            lines.push(format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"tok{i} "}}}}}}"#
            ));
        }
        lines.extend(
            [CB_STOP, MSG_STOP, RESULT_SUCCESS]
                .iter()
                .map(ToString::to_string),
        );
        let expected_text = (0..deltas).map(|i| format!("tok{i} ")).collect::<String>();

        let line_refs = lines.iter().map(String::as_str).collect::<Vec<_>>();
        let unthrottled = normalize_sequence(&line_refs);

        let msg_store = Arc::new(MsgStore::new());
        for line in &lines {
            msg_store.push_stdout(format!("{line}\n"));
        }
        msg_store.push_finished();
        let started = std::time::Instant::now();
        ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            Path::new("/tmp"),
            EntryIndexProvider::test_new(),
            HistoryStrategy::Default,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();

        let patches = msg_store
            .get_history()
            .into_iter()
            .filter_map(|msg| match msg {
                LogMsg::JsonPatch(patch) => Some(patch),
                _ => None,
            })
            .collect::<Vec<_>>();
        let throttled = patches
            .iter()
            .filter_map(extract_normalized_entry_from_patch)
            .collect::<BTreeMap<_, _>>()
            .into_values()
            .collect::<Vec<_>>();

        assert_eq!(
            serde_json::to_value(&throttled).unwrap(),
            serde_json::to_value(&unthrottled).unwrap()
        );
        assert_eq!(throttled.len(), 1);
        assert_eq!(throttled[0].content, expected_text);
        assert!(throttled[0].metadata.is_none());

        let replaces = patches
            .iter()
            .filter(|patch| matches!(patch.0.as_slice(), [json_patch::PatchOperation::Replace(_)]))
            .count();
        let max_replaces = 2 + elapsed.as_millis() as usize / 80;
        assert!(
            replaces <= max_replaces,
            "{replaces} replaces for {deltas} deltas in {elapsed:?} (allowed {max_replaces})"
        );
    }

    fn task_create_fields(
        entry: &NormalizedEntry,
    ) -> (
        &str,
        Option<&str>,
        Option<&str>,
        Option<u32>,
        bool,
        &ToolStatus,
    ) {
        match &entry.entry_type {
            NormalizedEntryType::ToolUse {
                action_type:
                    ActionType::TaskCreate {
                        description,
                        subagent_type,
                        result,
                        last_activity,
                        duration_ms,
                        ..
                    },
                status,
                ..
            } => (
                description.as_str(),
                subagent_type.as_deref(),
                last_activity.as_deref(),
                *duration_ms,
                result.is_some(),
                status,
            ),
            other => panic!("expected TaskCreate entry, got {other:?}"),
        }
    }

    fn task_control(entry: &NormalizedEntry) -> Option<&SubagentControl> {
        match &entry.entry_type {
            NormalizedEntryType::ToolUse {
                action_type: ActionType::TaskCreate { control, .. },
                ..
            } => control.as_ref(),
            other => panic!("expected TaskCreate entry, got {other:?}"),
        }
    }

    #[test]
    fn task_progress_tracks_activity_duration_and_subagent_type() {
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"tool_1","description":"Audit auth flow","task_type":"local_agent"}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"t1","tool_use_id":"tool_1","description":"Reading src/auth.rs","subagent_type":"Explore","usage":{"total_tokens":9601,"tool_uses":1,"duration_ms":7549}}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (description, subagent_type, last_activity, duration_ms, has_result, status) =
            task_create_fields(&entries[0]);
        assert_eq!(description, "Audit auth flow");
        assert_eq!(subagent_type, Some("Explore"));
        assert_eq!(last_activity, Some("Reading src/auth.rs"));
        assert_eq!(duration_ms, Some(7549));
        assert!(!has_result);
        assert!(matches!(status, ToolStatus::Created));
    }

    #[test]
    fn task_notification_completes_and_keeps_activity() {
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"tool_1","description":"Audit auth flow","task_type":"agent"}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"t1","tool_use_id":"tool_1","description":"Running checks","usage":{"duration_ms":9000}}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t1","tool_use_id":"tool_1","status":"completed","summary":"Audit finished"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (description, _, last_activity, duration_ms, _, status) =
            task_create_fields(&entries[0]);
        assert_eq!(description, "Audit finished");
        assert_eq!(last_activity, Some("Running checks"));
        assert_eq!(duration_ms, Some(9000));
        assert!(matches!(status, ToolStatus::Success));
    }

    #[test]
    fn task_notification_failure_marks_entry_failed() {
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"tool_1","description":"Audit auth flow"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t1","tool_use_id":"tool_1","status":"failed"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (_, _, _, _, _, status) = task_create_fields(&entries[0]);
        assert!(matches!(status, ToolStatus::Failed));
    }

    #[test]
    fn task_notification_stopped_marks_entry_failed() {
        // Real logs report user-interrupted tasks as "stopped"; success would
        // misreport them in the panel.
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"tool_1","description":"Audit auth flow"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t1","tool_use_id":"tool_1","status":"stopped"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (_, _, _, _, _, status) = task_create_fields(&entries[0]);
        assert!(matches!(status, ToolStatus::Failed));
    }

    #[test]
    fn task_started_with_both_role_keys_parses_and_prefers_specific() {
        // Real agent task_started events carry BOTH subagent_type and
        // task_type on the same line; parsing must accept that (an alias on
        // one field would reject it as a duplicate) and keep the specific role.
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"aca274fe7eda0ab76","tool_use_id":"tool_1","description":"Find Open PR dialog AI generation code","subagent_type":"Explore","task_type":"local_agent","prompt":"scan the dialogs"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (description, subagent_type, _, _, _, status) = task_create_fields(&entries[0]);
        assert_eq!(description, "Find Open PR dialog AI generation code");
        assert_eq!(subagent_type, Some("Explore"));
        assert!(matches!(status, ToolStatus::Created));
    }

    #[test]
    fn task_progress_after_tool_use_keeps_original_description() {
        // Tasks spawned via the Task TOOL store `Task: `desc`` as entry content;
        // progress replacements must keep the clean description as the title.
        let entries = normalize_sequence(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Task","input":{"subagent_type":"Explore","description":"Audit auth flow","prompt":"deep dive"}}]}}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"t1","tool_use_id":"tool_1","description":"Reading src/auth.rs","usage":{"duration_ms":100}}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (description, subagent_type, last_activity, _, _, _) = task_create_fields(&entries[0]);
        assert_eq!(description, "Audit auth flow");
        assert_eq!(subagent_type, Some("Explore"));
        assert_eq!(last_activity, Some("Reading src/auth.rs"));
    }

    #[test]
    fn task_tool_result_keeps_duration_and_sets_result() {
        // Foreground subagent (no task_started): the tool_result IS the final
        // report and must finalize the entry while keeping live metadata.
        let entries = normalize_sequence(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Task","input":{"subagent_type":"Explore","description":"Audit auth flow","prompt":"deep dive"}}]}}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"t1","tool_use_id":"tool_1","description":"Running checks","usage":{"duration_ms":12000}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"All good","is_error":false}]}}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (_, _, last_activity, duration_ms, has_result, status) =
            task_create_fields(&entries[0]);
        assert_eq!(last_activity, Some("Running checks"));
        assert_eq!(duration_ms, Some(12000));
        assert!(has_result);
        assert!(matches!(status, ToolStatus::Success));
    }

    #[test]
    fn background_launch_ack_does_not_finalize_running_task() {
        // A background task's tool_result is only the spawn ack; flashing
        // Success (and dropping the stop control) mid-run would be wrong.
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"tool_1","description":"Audit auth flow","task_type":"local_agent"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"Async agent launched successfully","is_error":false}]}}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let (_, _, _, _, has_result, status) = task_create_fields(&entries[0]);
        assert!(!has_result);
        assert!(matches!(status, ToolStatus::Created));
        let control = task_control(&entries[0]).expect("background task keeps its control");
        assert!(control.can_stop);
    }

    #[test]
    fn task_started_attaches_live_transcript_control() {
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"a0da1c1e716284dc6","tool_use_id":"tool_1","description":"Audit auth flow","task_type":"local_agent"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let control = task_control(&entries[0]).expect("task_started carries a control handle");
        assert!(control.can_stop);
        assert!(control.can_open_transcript);
        match &control.target {
            SubagentControlTarget::ClaudeCode {
                task_id,
                output_file,
            } => {
                assert_eq!(task_id, "a0da1c1e716284dc6");
                assert!(output_file.is_none());
            }
            other => panic!("expected ClaudeCode target, got {other:?}"),
        }
    }

    #[test]
    fn task_notification_output_file_enables_transcript_and_drops_stop() {
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"tool_1","description":"Audit auth flow","task_type":"local_agent"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t1","tool_use_id":"tool_1","status":"completed","output_file":"/tmp/tasks/t1.output","summary":"done"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let control = task_control(&entries[0]).expect("finished task keeps its identity");
        assert!(!control.can_stop);
        assert!(control.can_open_transcript);
        match &control.target {
            SubagentControlTarget::ClaudeCode { output_file, .. } => {
                assert_eq!(output_file.as_deref(), Some("/tmp/tasks/t1.output"));
            }
            other => panic!("expected ClaudeCode target, got {other:?}"),
        }
    }

    #[test]
    fn bash_task_empty_output_file_has_no_transcript() {
        // local_bash notifications without an output_file have nothing to open.
        let entries = normalize_sequence(&[
            r#"{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"tool_1","description":"Run tests","task_type":"local_bash"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"tool_1","status":"completed","output_file":""}"#,
        ]);
        assert_eq!(entries.len(), 1);
        let control = task_control(&entries[0]).expect("finished task keeps its identity");
        assert!(!control.can_open_transcript);
        assert!(!control.can_stop);
    }

    /// The wait notice explains a live spinner; once the awaited task reports
    /// back it has to stop spinning, or a finished conversation keeps claiming
    /// it is still waiting.
    #[tokio::test]
    async fn background_wait_notice_settles_when_the_task_finishes() {
        use std::sync::Arc;

        let msg_store = Arc::new(MsgStore::new_for_replay());
        for line in [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Bash","input":{"command":"sleep 90","description":"Demo"}}]}}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"tool_1","description":"Demo","task_type":"local_bash"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"Command running in background with ID: b1","is_error":false}]}}"#,
            &format!("{BACKGROUND_WAIT_MARKER}[\"sleep 90\"]"),
            r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"tool_1","status":"completed","summary":"Demo"}"#,
        ] {
            msg_store.push_stdout(format!("{line}\n"));
        }
        msg_store.push_finished();
        ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            Path::new("/tmp"),
            EntryIndexProvider::test_new(),
            HistoryStrategy::Default,
        )
        .await
        .unwrap();

        let entries = msg_store
            .get_replay_patches()
            .into_iter()
            .flatten()
            .filter_map(|patch| extract_normalized_entry_from_patch(&patch))
            .map(|(_, entry)| entry)
            .collect::<Vec<_>>();
        assert!(
            !entries.iter().any(|entry| matches!(
                entry.entry_type,
                NormalizedEntryType::BackgroundTasksWaiting { .. }
            )),
            "the wait notice should not survive the task it waited for: {entries:?}"
        );
        assert!(
            entries.iter().any(|entry| matches!(
                entry.entry_type,
                NormalizedEntryType::SystemMessage
            ) && entry.content == "Background tasks finished"),
            "expected the settled notice, got {entries:?}"
        );
    }

    /// Two tasks, one notification: the turn is still waiting, so the notice
    /// must keep spinning.
    #[tokio::test]
    async fn background_wait_notice_stays_while_a_task_is_still_running() {
        use std::sync::Arc;

        let msg_store = Arc::new(MsgStore::new_for_replay());
        for line in [
            &format!("{BACKGROUND_WAIT_MARKER}[\"sleep 90\",\"sleep 120\"]"),
            r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"tool_1","status":"completed","summary":"Demo"}"#,
        ] {
            msg_store.push_stdout(format!("{line}\n"));
        }
        msg_store.push_finished();
        ClaudeLogProcessor::process_logs(
            msg_store.clone(),
            Path::new("/tmp"),
            EntryIndexProvider::test_new(),
            HistoryStrategy::Default,
        )
        .await
        .unwrap();

        let entries = msg_store
            .get_replay_patches()
            .into_iter()
            .flatten()
            .filter_map(|patch| extract_normalized_entry_from_patch(&patch))
            .map(|(_, entry)| entry)
            .collect::<Vec<_>>();
        assert!(
            entries.iter().any(|entry| matches!(
                entry.entry_type,
                NormalizedEntryType::BackgroundTasksWaiting { .. }
            )),
            "one of two tasks ended; the notice must stay: {entries:?}"
        );
    }

    #[test]
    fn background_command_keeps_its_command_entry() {
        // Claude Code routes every Bash call through a `local_bash` task, so
        // the task events must not rewrite the command row as a subagent card.
        let entries = normalize_sequence(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Bash","input":{"command":"cargo build","description":"Build"}}]}}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"tool_1","description":"Build","task_type":"local_bash"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"Command running in background with ID: b1","is_error":false}]}}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"b1","tool_use_id":"tool_1","description":"Compiling"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"tool_1","status":"completed","output_file":"/tmp/tasks/b1.output","summary":"Build"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        match &entries[0].entry_type {
            NormalizedEntryType::ToolUse {
                action_type:
                    ActionType::CommandRun {
                        command, result, ..
                    },
                ..
            } => {
                assert_eq!(command, "cargo build");
                assert_eq!(
                    result.as_ref().and_then(|r| r.output.as_deref()),
                    Some("Command running in background with ID: b1")
                );
            }
            other => panic!("expected the command entry to survive, got {other:?}"),
        }
    }

    #[test]
    fn stopped_background_command_fails_its_command_entry() {
        // A killed background command only ever gets a successful launch ack as
        // its tool_result; without the notification status the row would stay
        // green forever.
        let entries = normalize_sequence(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Bash","input":{"command":"cargo build","description":"Build"}}]}}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"tool_1","description":"Build","task_type":"local_bash"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"Command running in background with ID: b1","is_error":false}]}}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"tool_1","status":"stopped","output_file":"/tmp/tasks/b1.output"}"#,
        ]);
        assert_eq!(entries.len(), 1);
        match &entries[0].entry_type {
            NormalizedEntryType::ToolUse {
                action_type:
                    ActionType::CommandRun {
                        command, result, ..
                    },
                status,
                ..
            } => {
                assert_eq!(command, "cargo build");
                assert!(matches!(status, ToolStatus::Failed));
                // The launch ack survives the status change.
                assert_eq!(
                    result.as_ref().and_then(|r| r.output.as_deref()),
                    Some("Command running in background with ID: b1")
                );
            }
            other => panic!("expected a failed command entry, got {other:?}"),
        }
    }

    #[test]
    fn foreground_task_has_no_control() {
        // No task_started ⇒ foreground subagent ⇒ no per-task stop exists;
        // exposing a control here would render a stop button that can't work.
        let entries = normalize_sequence(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Task","input":{"subagent_type":"Explore","description":"Audit auth flow","prompt":"deep dive"}}]}}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"t1","tool_use_id":"tool_1","description":"Reading src/auth.rs","usage":{"duration_ms":100}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_1","content":"report","is_error":false}]}}"#,
        ]);
        assert_eq!(entries.len(), 1);
        assert!(task_control(&entries[0]).is_none());
    }

    #[test]
    fn task_output_to_markdown_flattens_transcript() {
        let jsonl = concat!(
            r#"{"parentUuid":null,"isSidechain":true,"agentId":"a1","type":"user","message":{"role":"user","content":"Investigate the flow"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu1","name":"Read","input":{"file_path":"/tmp/x"}},{"type":"text","text":"Here is my report."}]}}"#,
            "\n",
            "not json\n",
        );
        let markdown = task_output_to_markdown(jsonl);
        assert!(markdown.contains("**User**\n\nInvestigate the flow"));
        assert!(markdown.contains("_Tool:_ `Read`"));
        assert!(markdown.contains("Here is my report."));
        assert_eq!(
            task_output_to_markdown(""),
            "_No transcript content._".to_string()
        );
    }

    #[test]
    fn plain_shell_output_is_shown_instead_of_an_empty_transcript() {
        // Claude Code 2.1.258 reports an output_file for local_bash tasks too;
        // it holds the command's raw (ANSI-coloured) output, not SDK JSONL.
        let output =
            "\x1b[32m\u{2713}\x1b[39m src/a.test.ts (3 tests)\n\n Test Files  1 passed (1)\n";
        let markdown = task_output_to_markdown(output);
        assert_eq!(
            markdown,
            "```\n\u{2713} src/a.test.ts (3 tests)\n\n Test Files  1 passed (1)\n```"
        );
        let entries = task_output_to_entries(output, "/tmp");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
        assert_eq!(entries[0].content, markdown);
        // The fence outgrows any backtick run inside the output.
        assert!(task_output_to_markdown("a ``` b").starts_with("````\n"));
        // JSON lines that are not Claude events are still plain output.
        assert!(task_output_to_markdown("{\"type\":\"log\",\"ok\":true}").starts_with("```\n"));
        // Whitespace-only output still reads as an empty transcript.
        assert_eq!(task_output_to_markdown(" \n"), "_No transcript content._");
    }

    #[test]
    fn task_output_entries_preserve_messages_thinking_and_tool_results() {
        let jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Run the checks"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspecting"},{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"{\"output\":\"ok\",\"exitCode\":0}","is_error":false}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}"#,
        );

        let entries = task_output_to_entries(jsonl, "/tmp");
        assert_eq!(entries.len(), 4);
        assert!(matches!(
            &entries[0],
            NormalizedEntry {
                entry_type: NormalizedEntryType::UserMessage,
                content,
                ..
            } if content == "Run the checks"
        ));
        assert!(matches!(
            &entries[1].entry_type,
            NormalizedEntryType::Thinking
        ));
        assert!(matches!(
            &entries[2].entry_type,
            NormalizedEntryType::ToolUse {
                action_type: ActionType::CommandRun { result: Some(result), .. },
                status: ToolStatus::Success,
                ..
            } if result.output.as_deref() == Some("ok")
        ));
        assert!(matches!(
            &entries[3].entry_type,
            NormalizedEntryType::AssistantMessage
        ));
    }

    #[test]
    fn task_output_entries_skip_replayed_and_empty_user_messages() {
        let jsonl = concat!(
            r#"{"type":"user","isReplay":true,"message":{"role":"user","content":"old prompt"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"  "}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Current answer"}]}}"#,
        );

        let entries = task_output_to_entries(jsonl, "/tmp");
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            &entries[0],
            NormalizedEntry {
                entry_type: NormalizedEntryType::AssistantMessage,
                content,
                ..
            } if content == "Current answer"
        ));
    }

    #[test]
    fn task_create_without_new_fields_still_deserializes() {
        // Logs written before last_activity/duration_ms existed must keep parsing.
        let action: ActionType = serde_json::from_str(
            r#"{"action":"task_create","description":"old","subagent_type":null,"result":null}"#,
        )
        .unwrap();
        match action {
            ActionType::TaskCreate {
                last_activity,
                duration_ms,
                ..
            } => {
                assert!(last_activity.is_none());
                assert!(duration_ms.is_none());
            }
            other => panic!("expected TaskCreate, got {other:?}"),
        }
    }
}
