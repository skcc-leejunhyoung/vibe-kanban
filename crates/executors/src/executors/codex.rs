pub mod client;
mod compat;
pub mod jsonrpc;
pub mod normalize_logs;
pub mod review;
pub mod slash_commands;
pub mod transcript;
use std::{
    collections::{BTreeMap, HashMap},
    env,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

// shortcut: serializes Vibe's startups only; remove when Codex locks its shared system-skills installer.
static APP_SERVER_STARTUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Returns the Codex home directory.
///
/// Checks the `CODEX_HOME` environment variable first, then falls back to `~/.codex`.
/// This allows users to configure a custom location for Codex configuration and state.
pub fn codex_home() -> Option<PathBuf> {
    if let Ok(codex_home) = env::var("CODEX_HOME")
        && !codex_home.trim().is_empty()
    {
        return Some(PathBuf::from(codex_home));
    }
    dirs::home_dir().map(|home| home.join(".codex"))
}

/// Path to Codex's `config.toml` inside the Codex home directory.
pub fn codex_config_path() -> Option<PathBuf> {
    codex_home().map(|home| home.join("config.toml"))
}

pub(crate) fn resolve_model(model: Option<&str>) -> (Option<&str>, bool) {
    match model.and_then(|m| m.strip_suffix("-fast")) {
        Some(base) => (Some(base), true),
        None => (model, false),
    }
}

/// Reasoning-effort choices a given Codex model exposes. Kept per-model so the
/// dropdown reflects what each tier actually supports rather than one blanket
/// list. Adjust the groupings here when a model's supported efforts change.
fn codex_reasoning_options(model_id: &str) -> Vec<ReasoningOption> {
    let efforts: &[&str] = match model_id {
        "gpt-6-astra" | "gpt-6-sol" | "gpt-5.6-sol" | "gpt-5.6-terra" => {
            &["low", "medium", "high", "xhigh", "max", "ultra"]
        }
        "gpt-6-luna" | "gpt-5.6-luna" => &["low", "medium", "high", "xhigh", "max"],
        // The v0.156.0 model catalog exposes the same base range for the
        // remaining picker-visible models.
        _ => &["low", "medium", "high", "xhigh"],
    };
    ReasoningOption::from_names(efforts.iter().map(|effort| effort.to_string()))
}

/// Whether a Codex model exposes the "fast" (high-throughput) service tier as a
/// toggle. Every model in the v0.156.0 catalog does; kept per-model so a future
/// tier-less model does not inherit the toggle.
fn codex_supports_fast(model_id: &str) -> bool {
    matches!(
        model_id,
        "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.6-luna"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-5.5"
    )
}

/// Provider id the Codex catalog is grouped under once `~/.codex/config.toml`
/// contributes providers of its own. Matches Codex's built-in default provider,
/// so passing it back as `model_provider` is a no-op.
const OPENAI_PROVIDER_ID: &str = "openai";

/// Suffix of Codex's profile files (`$CODEX_HOME/<name>.config.toml`).
const PROFILE_FILE_SUFFIX: &str = ".config.toml";

/// The `[model_providers.*]` declared in `~/.codex/config.toml`.
#[derive(Debug, Default, Deserialize)]
struct CodexConfigToml {
    #[serde(default)]
    model_providers: BTreeMap<String, CodexProviderToml>,
}

#[derive(Debug, Deserialize)]
struct CodexProviderToml {
    #[serde(default)]
    name: Option<String>,
}

/// The part of a profile file (`<name>.config.toml`) that names a model.
#[derive(Debug, Default, Deserialize)]
struct CodexProfileToml {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    model_provider: Option<String>,
}

/// A model served by a user-declared provider.
#[derive(Debug, Clone, PartialEq)]
struct CustomModel {
    model: String,
    provider_id: String,
    provider_name: String,
}

/// Codex keeps no per-provider model list, so the models come from the user's
/// profile files — the same ones `codex --profile <name>` layers on. The app
/// server accepts neither `--profile` nor a `profile` override, so only the
/// model/provider pair is taken from a profile and sent per thread; that is
/// also why the provider has to live in the base `config.toml`.
fn parse_custom_models<'a>(
    config_raw: &str,
    profile_raws: impl IntoIterator<Item = &'a str>,
) -> Vec<CustomModel> {
    let config: CodexConfigToml = toml::from_str(config_raw).unwrap_or_default();
    let mut models: Vec<CustomModel> = Vec::new();
    for raw in profile_raws {
        let profile: CodexProfileToml = toml::from_str(raw).unwrap_or_default();
        let (Some(model), Some(provider_id)) = (profile.model, profile.model_provider) else {
            continue;
        };
        let Some(provider) = config.model_providers.get(&provider_id) else {
            continue;
        };
        if models
            .iter()
            .any(|m| m.model == model && m.provider_id == provider_id)
        {
            continue;
        }
        models.push(CustomModel {
            model,
            provider_name: provider.name.clone().unwrap_or_else(|| provider_id.clone()),
            provider_id,
        });
    }
    models
}

fn custom_models() -> Vec<CustomModel> {
    let Some(home) = codex_home() else {
        return Vec::new();
    };
    let Ok(config_raw) = std::fs::read_to_string(home.join("config.toml")) else {
        return Vec::new();
    };
    let mut profile_paths: Vec<PathBuf> = std::fs::read_dir(&home)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(PROFILE_FILE_SUFFIX))
        })
        .collect();
    profile_paths.sort();
    let profile_raws: Vec<String> = profile_paths
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    parse_custom_models(&config_raw, profile_raws.iter().map(String::as_str))
}

/// Codex's own models carry no provider, so the selector stays flat until a
/// user-defined provider shows up. Once one does the whole list has to be
/// provider-scoped — the picker otherwise files the provider-less models under
/// whichever provider comes first.
fn merge_custom_models(selector: &mut ModelSelectorConfig, custom: Vec<CustomModel>) {
    if custom.is_empty() {
        return;
    }

    selector.providers.push(ModelProvider {
        id: OPENAI_PROVIDER_ID.to_string(),
        name: "OpenAI".to_string(),
    });
    for model in &mut selector.models {
        model.provider_id = Some(OPENAI_PROVIDER_ID.to_string());
    }
    selector.default_model = selector
        .default_model
        .take()
        .map(|id| format!("{OPENAI_PROVIDER_ID}/{id}"));

    for custom in custom {
        if !selector
            .providers
            .iter()
            .any(|provider| provider.id == custom.provider_id)
        {
            selector.providers.push(ModelProvider {
                id: custom.provider_id.clone(),
                name: custom.provider_name,
            });
        }
        selector.models.push(ModelInfo {
            // ponytail: base effort range for every custom provider; per-provider
            // lists if one ever rejects `reasoning.effort`.
            reasoning_options: codex_reasoning_options(&custom.model),
            id: custom.model.clone(),
            name: custom.model,
            provider_id: Some(custom.provider_id),
            // A third-party model has no fast tier.
            service_tiers: Vec::new(),
        });
    }
}

fn with_custom_models(mut selector: ModelSelectorConfig) -> ModelSelectorConfig {
    merge_custom_models(&mut selector, custom_models());
    selector
}

/// What a selector model id addresses. Custom entries are `provider/model`,
/// everything else is a plain Codex model (optionally `openai/`-scoped).
#[derive(Debug, PartialEq)]
enum SelectedModel {
    Model(String),
    Custom { provider_id: String, model: String },
}

fn resolve_selected_model(model_id: &str, custom: &[CustomModel]) -> SelectedModel {
    let Some((provider_id, rest)) = model_id.split_once('/') else {
        return SelectedModel::Model(model_id.to_string());
    };
    // Custom providers are checked first so one literally named `openai`
    // still routes its own models.
    if custom.iter().any(|m| m.provider_id == provider_id) {
        return SelectedModel::Custom {
            provider_id: provider_id.to_string(),
            model: rest.to_string(),
        };
    }
    if provider_id == OPENAI_PROVIDER_ID {
        return SelectedModel::Model(rest.to_string());
    }
    // A model name that merely contains a slash (`vendor/model`) is not scoped.
    SelectedModel::Model(model_id.to_string())
}

/// Static fallback model catalog, shown until (or instead of, on probe
/// failure) the live `model/list` result from the app server.
fn static_model_selector() -> ModelSelectorConfig {
    with_custom_models(static_openai_models())
}

fn static_openai_models() -> ModelSelectorConfig {
    let model = |id: &str, name: &str| ModelInfo {
        id: id.to_string(),
        name: name.to_string(),
        provider_id: None,
        reasoning_options: codex_reasoning_options(id),
        service_tiers: if codex_supports_fast(id) {
            vec![ModelServiceTier {
                id: "priority".into(),
                name: "Fast".into(),
            }]
        } else {
            vec![]
        },
    };

    ModelSelectorConfig {
        models: vec![
            model("gpt-6-astra", "GPT-6-Astra"),
            model("gpt-6-sol", "GPT-6-Sol"),
            model("gpt-6-luna", "GPT-6-Luna"),
            model("gpt-5.6-sol", "GPT-5.6-Sol"),
            model("gpt-5.6-terra", "GPT-5.6-Terra"),
            model("gpt-5.6-luna", "GPT-5.6-Luna"),
            model("gpt-5.5", "GPT-5.5"),
        ],
        permissions: vec![
            PermissionPolicy::Auto,
            PermissionPolicy::DontAsk,
            PermissionPolicy::Supervised,
            PermissionPolicy::Plan,
        ],
        ..Default::default()
    }
}

fn advertised_service_tiers(model: &codex_app_server_protocol::Model) -> Vec<ModelServiceTier> {
    let mut tiers = Vec::<ModelServiceTier>::new();
    for (id, name) in model
        .service_tiers
        .iter()
        .map(|t| (t.id.as_str(), t.name.as_str()))
        .chain(
            model
                .additional_speed_tiers
                .iter()
                .map(|t| (t.as_str(), "")),
        )
    {
        let id = if id == "fast" { "priority" } else { id };
        if id.is_empty() || tiers.iter().any(|tier| tier.id == id) {
            continue;
        }
        let name = if name.is_empty() {
            match id {
                "priority" => "Fast",
                "ultrafast" => "Ultrafast",
                _ => id,
            }
        } else {
            name
        };
        tiers.push(ModelServiceTier {
            id: id.into(),
            name: name.into(),
        });
    }
    tiers
}

fn validate_advertised_tier(
    models: &[codex_app_server_protocol::Model],
    model: &str,
    tier: &str,
) -> Result<(), ExecutorError> {
    let tiers = models
        .iter()
        .find(|entry| entry.model == model)
        .map(advertised_service_tiers)
        .unwrap_or_default();
    if tiers.iter().any(|entry| entry.id == tier) {
        return Ok(());
    }
    let supported = tiers
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<Vec<_>>();
    Err(ExecutorError::Io(std::io::Error::other(format!(
        "Codex model {model} does not advertise tier {tier} (available tiers: {supported:?})"
    ))))
}

/// Convert the app server's live `model/list` catalog into the shared selector
/// config. Returns `None` when no picker-visible model is present so callers
/// keep the static fallback list. Stays free of `~/.codex/config.toml` — the
/// caller folds the custom profiles in, so this is testable without a home
/// directory.
fn model_selector_from_live(
    models: &[codex_app_server_protocol::Model],
) -> Option<ModelSelectorConfig> {
    let mut seen = std::collections::HashSet::new();
    let mut infos: Vec<ModelInfo> = Vec::new();
    let mut default_model = None;

    for model in models.iter().filter(|m| !m.hidden) {
        let id = model.model.clone();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        if model.is_default && default_model.is_none() {
            default_model = Some(id.clone());
        }

        let mut reasoning_options = ReasoningOption::from_names(
            model
                .supported_reasoning_efforts
                .iter()
                .map(|option| option.reasoning_effort.as_str().to_string()),
        );
        let default_effort = model.default_reasoning_effort.as_str();
        for option in &mut reasoning_options {
            option.is_default = option.id == default_effort;
        }

        let service_tiers = advertised_service_tiers(model);
        infos.push(ModelInfo {
            id,
            name: model.display_name.clone(),
            provider_id: None,
            reasoning_options,
            service_tiers,
        });
    }

    if infos.is_empty() {
        return None;
    }

    Some(ModelSelectorConfig {
        models: infos,
        default_model,
        permissions: vec![
            PermissionPolicy::Auto,
            PermissionPolicy::DontAsk,
            PermissionPolicy::Supervised,
            PermissionPolicy::Plan,
        ],
        ..Default::default()
    })
}

async fn collect_model_pages<F, Fut>(
    mut fetch: F,
) -> Result<Vec<codex_app_server_protocol::Model>, ExecutorError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<
            Output = Result<codex_app_server_protocol::ModelListResponse, ExecutorError>,
        >,
{
    let mut cursor = None;
    let mut models = Vec::new();
    loop {
        let response = fetch(cursor).await?;
        models.extend(response.data);
        cursor = response.next_cursor;
        if cursor.is_none() {
            return Ok(models);
        }
    }
}

pub(crate) fn fork_params_from(thread_id: String, params: ThreadStartParams) -> ThreadForkParams {
    ThreadForkParams {
        thread_id,
        exclude_turns: true,
        model: params.model,
        model_provider: params.model_provider,
        cwd: params.cwd,
        approval_policy: params.approval_policy,
        sandbox: params.sandbox,
        config: params.config,
        base_instructions: params.base_instructions,
        developer_instructions: params.developer_instructions,
        service_tier: params.service_tier,
        ..Default::default()
    }
}

fn resume_params_from(thread_id: String, params: ThreadStartParams) -> ThreadResumeParams {
    ThreadResumeParams {
        thread_id,
        exclude_turns: true,
        model: params.model,
        model_provider: params.model_provider,
        cwd: params.cwd,
        approval_policy: params.approval_policy,
        sandbox: params.sandbox,
        config: params.config,
        base_instructions: params.base_instructions,
        developer_instructions: params.developer_instructions,
        service_tier: params.service_tier,
        ..Default::default()
    }
}

/// Codex walks a thread's whole fork lineage on every fork and resume, one
/// scan of its sessions directory per ancestor (~22 ms each with 14k rollouts;
/// a resume walks it about three times). Threads up to this deep are resumed
/// in place, which keeps the lineage at its depth.
const MAX_RESUMED_LINEAGE: usize = 16;

/// Threads in `thread_id`'s fork lineage, counted up to one past
/// [`MAX_RESUMED_LINEAGE`]. `thread/read` does not walk the lineage.
async fn lineage_depth(client: &AppServerClient, thread_id: &str) -> usize {
    let mut current = thread_id.to_string();
    for depth in 1..=MAX_RESUMED_LINEAGE {
        match client.thread_read(current).await {
            Ok(response) => match response.thread.forked_from_id {
                Some(parent) => current = parent,
                None => return depth,
            },
            // Unknown: let thread/resume (or the fork after it) report it.
            Err(_) => return depth,
        }
    }
    MAX_RESUMED_LINEAGE + 1
}

/// Leave a lineage too deep to reload for a new thread. Earlier builds forked
/// once per turn, so a long-running session reached thousands of ancestors:
/// every start then took tens of seconds and Codex could no longer list the
/// thread's history.
async fn start_over(
    client: &AppServerClient,
    old_thread_id: &str,
    mut params: ThreadStartParams,
) -> Result<(String, String), ExecutorError> {
    let note = format!(
        "This conversation continues Codex thread {old_thread_id}, whose history grew too \
deep to reload. Its turns are not in your context. Vibe Kanban keeps them: `vk session list .`, \
then `vk session executions <session>` and `vk session log <execution>`."
    );
    params.developer_instructions = Some(match params.developer_instructions {
        Some(own) if !own.trim().is_empty() => format!("{own}\n\n{note}"),
        _ => note,
    });
    let response = client.thread_start(params).await?;
    slash_commands::log_event_notification(
        client.log_writer(),
        EventMsg::Warning(WarningEvent {
            message: "The Codex thread grew too deep to reload, so this turn starts a new one. \
Earlier turns stay visible here but are no longer in the agent's context."
                .to_string(),
        }),
    )
    .await?;
    Ok((response.thread.id, response.model))
}

/// Continue `thread_id` for another turn, returning the thread to run it on
/// and that thread's model.
///
/// The thread is resumed in place, so the cost of the next start stays
/// constant however long the session runs. A fork remains for cutting off
/// dropped turns and for a thread Codex will not resume (another process
/// still holds it); a lineage too deep to reload starts over.
pub(crate) async fn continue_thread(
    client: &AppServerClient,
    thread_id: String,
    discard_from_turn: Option<String>,
    params: ThreadStartParams,
) -> Result<(String, String), ExecutorError> {
    if lineage_depth(client, &thread_id).await > MAX_RESUMED_LINEAGE {
        return start_over(client, &thread_id, params).await;
    }
    if let Some(turn_id) = discard_from_turn {
        let mut fork = fork_params_from(thread_id.clone(), params.clone());
        fork.before_turn_id = Some(turn_id);
        match client.thread_fork(fork).await {
            Ok(response) => return Ok((response.thread.id, response.model)),
            // A session that keeps its dropped turns still beats one that
            // cannot continue at all.
            Err(err) => tracing::warn!("Codex could not fork before a dropped turn: {err}"),
        }
    }
    let resumed = async {
        let mut resume = resume_params_from(thread_id.clone(), params.clone());
        if resume.service_tier.is_none() {
            // An omitted serviceTier restores the old thread's tier. Set the host's current
            // config layer on this resume, including null when the host has no tier.
            let host = client.config_read(resume.cwd.clone(), false).await?.config;
            resume
                .config
                .get_or_insert_with(HashMap::new)
                .insert("service_tier".into(), serde_json::json!(host.service_tier));
        }
        client.thread_resume(resume).await
    }
    .await;
    match resumed {
        Ok(response) => return Ok((response.thread.id, response.model)),
        Err(err) => tracing::warn!("Codex thread/resume failed, forking instead: {err}"),
    }
    let response = client
        .thread_fork(fork_params_from(thread_id, params))
        .await?;
    Ok((response.thread.id, response.model))
}

use async_trait::async_trait;
use codex_app_server_protocol::{
    AskForApproval as V2AskForApproval, ReviewTarget, SandboxMode as V2SandboxMode,
    ThreadForkParams, ThreadResumeParams, ThreadStartParams, UserInput,
};
use codex_protocol::{
    config_types::ServiceTier,
    protocol::{EventMsg, WarningEvent},
};
use derivative::Derivative;
use futures::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum_macros::AsRefStr;
use tokio::process::Command;
use ts_rs::TS;
use workspace_utils::{command_ext::GroupSpawnNoWindowExt, msg_store::MsgStore};

use self::{
    client::{AppServerClient, LogWriter},
    jsonrpc::{ExitSignalSender, JsonRpcPeer},
    normalize_logs::{Error, normalize_logs},
};
use crate::{
    approvals::ExecutorApprovalService,
    command::{CmdOverrides, CommandBuildError, CommandBuilder, CommandParts, apply_overrides},
    env::ExecutionEnv,
    executor_discovery::ExecutorDiscoveredOptions,
    executors::{
        AppendPrompt, AvailabilityInfo, BaseCodingAgent, ExecutorError, ExecutorExitResult,
        SpawnedChild, StandardCodingAgentExecutor,
    },
    logs::utils::patch,
    model_selector::{
        ModelInfo, ModelProvider, ModelSelectorConfig, ModelServiceTier, PermissionPolicy,
        ReasoningOption,
    },
    profile::ExecutorConfig,
    stdout_dup::create_stdout_pipe_writer,
};

/// Sandbox policy modes for Codex
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum SandboxMode {
    Auto,
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// Determines when the user is consulted to approve Codex actions.
///
/// - `UnlessTrusted`: Read-only commands are auto-approved. Everything else will
///   ask the user to approve.
/// - `OnRequest`: The model decides when to ask the user for approval.
/// - `Never`: Commands never ask for approval. Commands that fail in the
///   restricted sandbox are not retried.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum AskForApproval {
    UnlessTrusted,
    #[serde(alias = "on-failure")]
    OnRequest,
    Never,
}

/// Reasoning effort advertised by Codex model discovery.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema)]
#[serde(transparent)]
#[ts(type = "string")]
pub struct ReasoningEffort(String);

impl ReasoningEffort {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ReasoningEffort {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() {
            Err("reasoning effort must not be empty")
        } else {
            Ok(Self(value.to_string()))
        }
    }
}

/// Model reasoning summary style
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum ReasoningSummary {
    Auto,
    Concise,
    Detailed,
    None,
}

/// Format for model reasoning summaries
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum ReasoningSummaryFormat {
    None,
    Experimental,
}

enum CodexSessionAction {
    Chat { prompt: String },
    Review { target: ReviewTarget },
}

#[derive(Derivative, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[derivative(Debug, PartialEq)]
pub struct Codex {
    #[serde(default)]
    pub append_prompt: AppendPrompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_for_approval: Option<AskForApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oss: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Codex service tier. Omit to inherit, use null for Standard.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[ts(optional, type = "string | null")]
    #[schemars(with = "Option<String>")]
    pub service_tier: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reasoning_summary: Option<ReasoningSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reasoning_summary_format: Option<ReasoningSummaryFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_apply_patch_tool: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,
    #[serde(default)]
    pub plan: bool,
    /// Block the request_user_input tool entirely (unattended runs). Auto keeps
    /// questions available while approvals stay off.
    #[serde(default)]
    pub dont_ask: bool,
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
    approvals: Option<Arc<dyn ExecutorApprovalService>>,
    /// Set for one follow-up: the turn its thread must be cut off before.
    #[serde(skip)]
    #[ts(skip)]
    #[derivative(PartialEq = "ignore")]
    discard_from_turn: Option<String>,
}

#[async_trait]
impl StandardCodingAgentExecutor for Codex {
    fn apply_overrides(&mut self, executor_config: &ExecutorConfig) {
        if let Some(sandbox) = &executor_config.sandbox_policy {
            self.sandbox = Some(sandbox.clone());
        }
        if let Some(model_id) = &executor_config.model_id {
            self.model = Some(model_id.clone());
            // A model override replaces the preset's model and its associated tier.
            self.service_tier = None;
        }
        if let Some(tier) = &executor_config.service_tier {
            self.service_tier = Some(tier.clone());
        }
        if let Some(reasoning_id) = &executor_config.reasoning_id
            && let Ok(reasoning_effort) = reasoning_id.parse()
        {
            self.model_reasoning_effort = Some(reasoning_effort)
        }
        if let Some(permission_policy) = &executor_config.permission_policy {
            match permission_policy {
                crate::model_selector::PermissionPolicy::Auto => {
                    self.ask_for_approval = Some(AskForApproval::Never);
                    self.plan = false;
                    self.dont_ask = false;
                }
                crate::model_selector::PermissionPolicy::DontAsk => {
                    self.ask_for_approval = Some(AskForApproval::Never);
                    self.plan = false;
                    self.dont_ask = true;
                }
                crate::model_selector::PermissionPolicy::Supervised => {
                    if matches!(self.ask_for_approval, None | Some(AskForApproval::Never)) {
                        self.ask_for_approval = Some(AskForApproval::UnlessTrusted);
                    }
                    self.plan = false;
                    self.dont_ask = false;
                }
                crate::model_selector::PermissionPolicy::Plan => {
                    self.plan = true;
                    self.dont_ask = false;
                }
            }
        }
    }

    fn use_approvals(&mut self, approvals: Arc<dyn ExecutorApprovalService>) {
        self.approvals = Some(approvals);
    }

    /// `codex exec` in a read-only sandbox without saving a session, so the
    /// thread and its history stay as they are. It sees the changes in the
    /// instructions, not the conversation.
    async fn generate_commit_message(
        &self,
        current_dir: &Path,
        _session_id: &str,
        instructions: &str,
        env: &ExecutionEnv,
    ) -> Result<Option<String>, ExecutorError> {
        let output_file =
            std::env::temp_dir().join(format!("vk-commit-message-{}.txt", uuid::Uuid::new_v4()));
        let mut params = vec![
            "exec".to_string(),
            "--ephemeral".into(),
            "--skip-git-repo-check".into(),
            "--sandbox".into(),
            "read-only".into(),
            "--color".into(),
            "never".into(),
            "--output-last-message".into(),
            output_file.to_string_lossy().into_owned(),
        ];
        let selected = self.thread_start_params(current_dir, self.selected_model());
        if let Some(model) = selected.model {
            params.extend(["--model".to_string(), model]);
        }
        if let Some(provider) = selected.model_provider {
            params.extend([
                "--config".to_string(),
                format!("model_provider={provider:?}"),
            ]);
        }
        if let Some(effort) = &self.model_reasoning_effort {
            params.extend([
                "--config".to_string(),
                format!("model_reasoning_effort={:?}", effort.as_str()),
            ]);
        }
        // Instructions come from stdin.
        params.push("-".into());
        let builder = CommandBuilder::new(Self::base_command()).params(params);
        let (program, args) = apply_overrides(builder, &self.cmd)?
            .build_initial()?
            .into_resolved()
            .await?;
        let mut command = Command::new(program);
        command.current_dir(current_dir).args(&args);
        env.clone()
            .with_profile(&self.cmd)
            .apply_to_command(&mut command);
        let printed = super::utils::run_for_text(command, instructions, "Codex").await;
        let last_message = tokio::fs::read_to_string(&output_file).await.ok();
        let _ = tokio::fs::remove_file(&output_file).await;
        let printed = printed?;
        Ok(Some(
            last_message
                .filter(|message| !message.trim().is_empty())
                .unwrap_or(printed),
        ))
    }

    fn discard_from_message(&mut self, message_id: &str) {
        self.discard_from_turn = Some(message_id.to_string());
    }

    async fn spawn(
        &self,
        current_dir: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.spawn_slash_command(current_dir, prompt, None, env)
            .await
    }

    async fn spawn_follow_up(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: &str,
        _reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.spawn_slash_command(current_dir, prompt, Some(session_id), env)
            .await
    }

    fn normalize_logs(
        &self,
        msg_store: Arc<MsgStore>,
        worktree_path: &Path,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        normalize_logs(msg_store, worktree_path)
    }

    fn default_mcp_config_path(&self) -> Option<PathBuf> {
        codex_config_path()
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        if let Some(timestamp) = codex_home()
            .and_then(|home| std::fs::metadata(home.join("auth.json")).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
        {
            return AvailabilityInfo::LoginDetected {
                last_auth_timestamp: timestamp,
            };
        }

        let mcp_config_found = self
            .default_mcp_config_path()
            .map(|p| p.exists())
            .unwrap_or(false);

        let installation_indicator_found = codex_home()
            .map(|home| home.join("version.json").exists())
            .unwrap_or(false);

        if mcp_config_found || installation_indicator_found {
            AvailabilityInfo::InstallationFound
        } else {
            AvailabilityInfo::NotFound
        }
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        use crate::model_selector::*;
        let permission_policy = if self.plan {
            PermissionPolicy::Plan
        } else if matches!(self.ask_for_approval, None | Some(AskForApproval::Never)) {
            if self.dont_ask {
                PermissionPolicy::DontAsk
            } else {
                PermissionPolicy::Auto
            }
        } else {
            PermissionPolicy::Supervised
        };

        ExecutorConfig {
            executor: BaseCodingAgent::Codex,
            variant: None,
            model_id: self.model.clone(),
            agent_id: None,
            reasoning_id: self
                .model_reasoning_effort
                .as_ref()
                .map(|e| e.as_str().to_string()),
            service_tier: self.service_tier.clone(),
            sandbox_policy: self.sandbox.clone(),
            permission_policy: Some(permission_policy),
        }
    }

    async fn discover_options(
        &self,
        _workdir: Option<&std::path::Path>,
        _repo_path: Option<&std::path::Path>,
    ) -> Result<futures::stream::BoxStream<'static, json_patch::Patch>, ExecutorError> {
        use crate::{
            executor_discovery::ExecutorConfigCacheKey,
            executors::utils::{ProbeSlot, acquire_discovery_probe, executor_options_cache},
        };

        // The model catalog is account-level, not workdir-specific: one global
        // cache entry per command override set.
        let cache = executor_options_cache();
        let cache_key = ExecutorConfigCacheKey::new(
            None,
            serde_json::to_string(&self.cmd).unwrap_or_default(),
            BaseCodingAgent::Codex,
        );
        let mut initial_options = cache
            .get_stale(&cache_key)
            .map(|cached| cached.as_ref().clone())
            .unwrap_or_else(static_discovered_options);
        initial_options.loading_models = true;
        let initial_patch = patch::executor_discovered_options(initial_options);

        let this = self.clone();
        let discovery_stream = async_stream::stream! {
            // Share one app-server probe per catalog: a fresh cache entry is
            // served as-is, and concurrent callers wait for the first probe
            // instead of each spawning `codex app-server`.
            let probe = match acquire_discovery_probe(&cache_key).await {
                ProbeSlot::Cached(cached) => {
                    yield patch::executor_discovered_options(
                        cached.as_ref().clone().with_loading(false),
                    );
                    return;
                }
                ProbeSlot::Probe(probe) => probe,
            };
            let live = match this.fetch_live_models().await {
                Ok(models) => model_selector_from_live(&models).map(with_custom_models),
                Err(e) => {
                    // Keep the static fallback list; the selector stays usable.
                    tracing::warn!("Failed to discover Codex models: {e}");
                    None
                }
            };
            if let Some(model_selector) = &live {
                let mut final_options = static_discovered_options();
                final_options.model_selector = model_selector.clone();
                executor_options_cache().put(cache_key, final_options);
            }
            // Cache written (or nothing worth caching): release before yielding
            // so a slow consumer never holds up the next caller's probe.
            drop(probe);
            if let Some(model_selector) = live {
                yield patch::update_providers(model_selector.providers);
                yield patch::update_models(model_selector.models);
                yield patch::update_default_model(model_selector.default_model);
            }
            yield patch::models_loaded();
        };

        Ok(Box::pin(
            futures::stream::once(async move { initial_patch }).chain(discovery_stream),
        ))
    }

    async fn spawn_review(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command_parts = self.build_command_builder()?.build_initial()?;
        let review_target = ReviewTarget::Custom {
            instructions: prompt.to_string(),
        };
        let action = CodexSessionAction::Review {
            target: review_target,
        };
        self.spawn_inner(current_dir, command_parts, action, session_id, env)
            .await
    }
}

/// How long the short-lived `codex app-server` model probe may take before we
/// fall back to the static catalog.
const MODEL_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Offline thread-transcript probes read rollouts from disk; same order of
/// work as model discovery.
const THREAD_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn static_discovered_options() -> ExecutorDiscoveredOptions {
    ExecutorDiscoveredOptions {
        model_selector: static_model_selector(),
        slash_commands: slash_commands::hardcoded_slash_commands(),
        ..Default::default()
    }
}

impl Codex {
    /// What `self.model` addresses. The selector stores custom entries as
    /// `provider/model`, and both the session override and the agent config
    /// land in the same field, so this is resolved once at spawn time.
    fn selected_model(&self) -> Option<SelectedModel> {
        self.model
            .as_deref()
            .map(|model| resolve_selected_model(model, &custom_models()))
    }

    pub fn base_command() -> &'static str {
        "codex"
    }

    /// Ask a short-lived `codex app-server` for the model catalog visible to
    /// this installation/account.
    async fn fetch_live_models(
        &self,
    ) -> Result<Vec<codex_app_server_protocol::Model>, ExecutorError> {
        self.probe_app_server(MODEL_DISCOVERY_TIMEOUT, "discovering Codex models", {
            |client| async move { collect_model_pages(|cursor| client.model_list(cursor)).await }
        })
        .await
    }

    /// Check the effective explicit tier against the live catalog before
    /// creating a follow-up execution or consuming a queued message.
    pub async fn validate_followup_tier(&self) -> Result<(), ExecutorError> {
        let selected = self.selected_model();
        let (model, fast) = match &selected {
            Some(SelectedModel::Model(id)) => resolve_model(Some(id)),
            Some(SelectedModel::Custom { .. }) => return Ok(()),
            None => (None, false),
        };
        let Some(Some(tier)) = self.effective_service_tier(fast) else {
            return Ok(());
        };
        let models = self.fetch_live_models().await.map_err(|error| {
            ExecutorError::Io(std::io::Error::other(format!(
                "Could not verify Codex tier {tier}: {error}"
            )))
        })?;
        let model = model
            .or_else(|| {
                models
                    .iter()
                    .find(|entry| entry.is_default)
                    .map(|entry| entry.model.as_str())
            })
            .ok_or_else(|| {
                ExecutorError::Io(std::io::Error::other(
                    "Could not verify the Codex tier because the default model is unknown",
                ))
            })?;
        validate_advertised_tier(&models, model, &tier)
    }

    /// Resolve the execution host's layered configuration without starting a thread.
    pub async fn host_service_tier(
        &self,
        cwd: Option<String>,
    ) -> Result<Option<String>, ExecutorError> {
        self.probe_app_server(
            MODEL_DISCOVERY_TIMEOUT,
            "reading the Codex service tier",
            |client| async move { Ok(client.config_read(cwd, false).await?.config.service_tier) },
        )
        .await
    }

    /// Query account limits without starting a conversation or inference turn.
    pub async fn read_account_usage(
        &self,
    ) -> Result<crate::usage::AgentUsageSnapshot, ExecutorError> {
        let response = self
            .probe_app_server(
                std::time::Duration::from_secs(30),
                "reading Codex usage",
                |client| async move { client.get_account_rate_limits().await },
            )
            .await?;
        Ok(crate::usage::parse_codex_usage(response))
    }

    /// Read a (sub)thread's transcript from a short-lived `codex app-server`.
    /// Threads persist in CODEX_HOME rollouts, so this works after the session
    /// process that spawned the thread has exited.
    pub async fn read_thread_transcript(
        &self,
        thread_id: &str,
    ) -> Result<codex_app_server_protocol::Thread, ExecutorError> {
        let thread_id = thread_id.to_string();
        self.probe_app_server(THREAD_READ_TIMEOUT, "reading Codex thread", {
            |client| async move {
                client
                    .thread_read_full(thread_id)
                    .await
                    .map(|resp| resp.thread)
            }
        })
        .await
    }

    /// Spawn a short-lived `codex app-server`, initialize it, run `task`, then
    /// tear the process down again.
    async fn probe_app_server<T, F, Fut>(
        &self,
        timeout: std::time::Duration,
        what: &str,
        task: F,
    ) -> Result<T, ExecutorError>
    where
        F: FnOnce(Arc<AppServerClient>) -> Fut,
        Fut: std::future::Future<Output = Result<T, ExecutorError>>,
    {
        let command_parts = self.build_command_builder()?.build_initial()?;
        let (program_path, args) = command_parts.into_resolved().await?;
        let startup = APP_SERVER_STARTUP.lock().await;

        let mut process = Command::new(program_path);
        process
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .env("NPM_CONFIG_LOGLEVEL", "error")
            .env("NODE_NO_WARNINGS", "1")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "error")
            .args(&args);

        ExecutionEnv::new(crate::env::RepoContext::default(), false, String::new())
            .with_profile(&self.cmd)
            .apply_to_command(&mut process);

        let mut child = process.group_spawn_no_window()?;
        let child_stdout = child.inner().stdout.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Codex app server missing stdout"))
        })?;
        let child_stdin = child.inner().stdin.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Codex app server missing stdin"))
        })?;

        let cancel = tokio_util::sync::CancellationToken::new();
        let (exit_signal_tx, _exit_signal_rx) = tokio::sync::oneshot::channel();
        let client = AppServerClient::new(
            LogWriter::new(tokio::io::sink()),
            None,
            false,
            false,
            None,
            crate::env::RepoContext::default(),
            false,
            String::new(),
            cancel.clone(),
        );
        let rpc_peer = JsonRpcPeer::spawn(
            child_stdin,
            child_stdout,
            client.clone(),
            ExitSignalSender::new(exit_signal_tx),
            cancel.clone(),
        );
        client.connect(rpc_peer);

        let result = tokio::time::timeout(timeout, async {
            client.initialize().await?;
            drop(startup);
            task(client.clone()).await
        })
        .await;

        cancel.cancel();
        let _ = child.kill().await;

        match result {
            Ok(inner) => inner,
            Err(_) => Err(ExecutorError::Io(std::io::Error::other(format!(
                "Timed out {what}"
            )))),
        }
    }

    fn build_command_builder(&self) -> Result<CommandBuilder, CommandBuildError> {
        let mut builder = CommandBuilder::new(Self::base_command());
        builder = builder.extend_params(["app-server"]);
        if self.oss.unwrap_or(false) {
            builder = builder.extend_params(["--oss"]);
        }

        apply_overrides(builder, &self.cmd)
    }

    /// Session-wide rules join the profile's developer instructions. Codex
    /// injects them once per thread and again after every compaction.
    fn build_thread_start_params(&self, cwd: &Path, env: &ExecutionEnv) -> ThreadStartParams {
        let mut params = self.thread_start_params(cwd, self.selected_model());
        params.developer_instructions =
            env.with_system_instructions(params.developer_instructions.as_deref());
        // The scratch dir sits beside the repo, outside the sandbox's cwd.
        // ponytail: replaces a writable_roots list from the user's config.toml.
        if params.sandbox == Some(V2SandboxMode::WorkspaceWrite)
            && let Some(dir) = env.vars.get(workspace_utils::path::SCRATCH_DIR_ENV)
        {
            params.config.get_or_insert_with(HashMap::new).insert(
                "sandbox_workspace_write.writable_roots".to_string(),
                Value::Array(vec![Value::String(dir.clone())]),
            );
        }
        params
    }

    fn thread_start_params(
        &self,
        cwd: &Path,
        selected: Option<SelectedModel>,
    ) -> ThreadStartParams {
        let sandbox = match self.sandbox.as_ref() {
            None | Some(SandboxMode::Auto) => Some(V2SandboxMode::WorkspaceWrite), // match the Auto preset in codex
            Some(SandboxMode::ReadOnly) => Some(V2SandboxMode::ReadOnly),
            Some(SandboxMode::WorkspaceWrite) => Some(V2SandboxMode::WorkspaceWrite),
            Some(SandboxMode::DangerFullAccess) => Some(V2SandboxMode::DangerFullAccess),
        };

        let approval_policy = match self.ask_for_approval.as_ref() {
            None if matches!(self.sandbox.as_ref(), None | Some(SandboxMode::Auto)) => {
                // match the Auto preset in codex
                Some(V2AskForApproval::OnRequest)
            }
            None => None,
            Some(AskForApproval::UnlessTrusted) => Some(V2AskForApproval::UnlessTrusted),
            Some(AskForApproval::OnRequest) => Some(V2AskForApproval::OnRequest),
            Some(AskForApproval::Never) => Some(V2AskForApproval::Never),
        };

        let mut config = self.build_config_overrides();
        // The workspace-write sandbox blocks the network, which would cut the
        // `vk` CLI (and any other local HTTP call) off from the server.
        if matches!(sandbox, Some(V2SandboxMode::WorkspaceWrite)) {
            config.get_or_insert_with(HashMap::new).insert(
                "sandbox_workspace_write.network_access".to_string(),
                Value::Bool(true),
            );
        }
        // V1 top-level params that moved into config overrides in v2
        if let Some(profile) = &self.profile {
            config
                .get_or_insert_with(HashMap::new)
                .insert("profile".to_string(), Value::String(profile.clone()));
        }
        if let Some(include) = self.include_apply_patch_tool {
            config
                .get_or_insert_with(HashMap::new)
                .insert("include_apply_patch_tool".to_string(), Value::Bool(include));
        }
        if let Some(compact) = &self.compact_prompt {
            config
                .get_or_insert_with(HashMap::new)
                .insert("compact_prompt".to_string(), Value::String(compact.clone()));
        }
        // Questions are available in every policy except DontAsk; the flag is
        // independent of approval_policy (Never only disables approvals).
        if !self.dont_ask {
            let map = config.get_or_insert_with(HashMap::new);
            map.insert(
                "features.default_mode_request_user_input".to_string(),
                Value::Bool(true),
            );
            map.insert(
                "suppress_unstable_features_warning".to_string(),
                Value::Bool(true),
            );
        }

        let (model, is_fast) = match &selected {
            Some(SelectedModel::Model(model)) => {
                let (model, is_fast) = resolve_model(Some(model.as_str()));
                (model.map(str::to_string), is_fast)
            }
            // A third-party model has no fast tier to strip.
            Some(SelectedModel::Custom { model, .. }) => (Some(model.clone()), false),
            None => (None, false),
        };
        let service_tier = self.effective_service_tier(is_fast);

        ThreadStartParams {
            model,
            cwd: Some(cwd.to_string_lossy().to_string()),
            approval_policy,
            sandbox,
            config,
            base_instructions: self.base_instructions.clone(),
            model_provider: match &selected {
                Some(SelectedModel::Custom { provider_id, .. }) => Some(provider_id.clone()),
                _ => self.model_provider.clone(),
            },
            developer_instructions: self.developer_instructions.clone(),
            service_tier,
            ..Default::default()
        }
    }

    fn effective_service_tier(&self, legacy_fast: bool) -> Option<Option<String>> {
        self.service_tier
            .clone()
            .or_else(|| legacy_fast.then(|| Some(ServiceTier::Fast.request_value().to_string())))
    }

    fn build_config_overrides(&self) -> Option<HashMap<String, Value>> {
        let mut overrides = HashMap::new();

        if let Some(effort) = &self.model_reasoning_effort {
            overrides.insert(
                "model_reasoning_effort".to_string(),
                Value::String(effort.as_str().to_string()),
            );
        }

        if let Some(summary) = &self.model_reasoning_summary {
            overrides.insert(
                "model_reasoning_summary".to_string(),
                Value::String(summary.as_ref().to_string()),
            );
        }

        if let Some(format) = &self.model_reasoning_summary_format
            && format != &ReasoningSummaryFormat::None
        {
            overrides.insert(
                "model_reasoning_summary_format".to_string(),
                Value::String(format.as_ref().to_string()),
            );
        }

        if overrides.is_empty() {
            None
        } else {
            Some(overrides)
        }
    }

    async fn spawn_inner(
        &self,
        current_dir: &Path,
        command_parts: CommandParts,
        action: CodexSessionAction,
        resume_session: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let params = self.build_thread_start_params(current_dir, env);
        let resume_session = resume_session.map(|s| s.to_string());
        let discard_from_turn = self.discard_from_turn.clone();

        self.spawn_app_server(
            current_dir,
            command_parts,
            env,
            move |client, _| async move {
                match action {
                    CodexSessionAction::Chat { prompt } => {
                        Self::launch_codex_agent(
                            params,
                            resume_session,
                            discard_from_turn,
                            prompt,
                            client,
                        )
                        .await
                    }
                    CodexSessionAction::Review { target } => {
                        review::launch_codex_review(
                            params,
                            resume_session,
                            discard_from_turn,
                            target,
                            client,
                        )
                        .await
                    }
                }
            },
        )
        .await
    }

    async fn launch_codex_agent(
        thread_start_params: ThreadStartParams,
        resume_session: Option<String>,
        discard_from_turn: Option<String>,
        combined_prompt: String,
        client: Arc<AppServerClient>,
    ) -> Result<(), ExecutorError> {
        let account = client.get_account().await?;
        if account.requires_openai_auth && account.account.is_none() {
            return Err(ExecutorError::AuthRequired(
                "Codex authentication required".to_string(),
            ));
        }

        let (thread_id, resolved_model) = match resume_session {
            None => {
                let response = client.thread_start(thread_start_params).await?;
                (response.thread.id, response.model)
            }
            Some(session_id) => {
                continue_thread(&client, session_id, discard_from_turn, thread_start_params).await?
            }
        };

        client.set_resolved_model(resolved_model);
        client.register_session(&thread_id).await?;
        let collaboration_mode = client.initial_collaboration_mode()?;
        client
            .turn_start_with_mode(
                thread_id,
                vec![UserInput::Text {
                    text: combined_prompt,
                    text_elements: vec![],
                }],
                Some(collaboration_mode),
            )
            .await?;

        Ok(())
    }

    /// Common boilerplate for spawning a Codex app server process
    /// Handles process spawning, stdout/stderr piping, exit signal handling, client initialization, and error logging.
    /// Delegates the actual Codex session logic to the provided `task` closure.
    async fn spawn_app_server<F, Fut>(
        &self,
        current_dir: &Path,
        command_parts: CommandParts,
        env: &ExecutionEnv,
        task: F,
    ) -> Result<SpawnedChild, ExecutorError>
    where
        F: FnOnce(Arc<AppServerClient>, ExitSignalSender) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<(), ExecutorError>> + Send + 'static,
    {
        let (program_path, args) = command_parts.into_resolved().await?;
        let startup = APP_SERVER_STARTUP.lock().await;

        let mut process = Command::new(program_path);
        process
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .current_dir(current_dir)
            .env("NPM_CONFIG_LOGLEVEL", "error")
            .env("NODE_NO_WARNINGS", "1")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "error")
            .args(&args);

        env.clone()
            .with_profile(&self.cmd)
            .apply_to_command(&mut process);

        let mut child = process.group_spawn_no_window()?;

        let child_stdout = child.inner().stdout.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Codex app server missing stdout"))
        })?;
        let child_stdin = child.inner().stdin.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Codex app server missing stdin"))
        })?;

        let new_stdout = create_stdout_pipe_writer(&mut child)?;
        let (exit_signal_tx, exit_signal_rx) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();

        let auto_approve = matches!(
            (&self.sandbox, &self.ask_for_approval),
            (Some(SandboxMode::DangerFullAccess), None)
        );
        let plan_mode = self.plan;
        let approvals = self.approvals.clone();
        let repo_context = env.repo_context.clone();
        let commit_reminder = env.commit_reminder;
        let commit_reminder_prompt = env.commit_reminder_prompt.clone();
        let cancel_for_task = cancel.clone();

        // Initialize the AppServerClient outside the task so a clone can be
        // handed to the container for live subagent control.
        let exit_signal_tx = ExitSignalSender::new(exit_signal_tx);
        let log_writer = LogWriter::new(new_stdout);
        let client = AppServerClient::new(
            log_writer.clone(),
            approvals,
            auto_approve,
            plan_mode,
            self.model_reasoning_effort
                .as_ref()
                .and_then(|effort| effort.as_str().parse().ok()),
            repo_context,
            commit_reminder,
            commit_reminder_prompt,
            cancel_for_task.clone(),
        );
        let rpc_peer = JsonRpcPeer::spawn(
            child_stdin,
            child_stdout,
            client.clone(),
            exit_signal_tx.clone(),
            cancel_for_task,
        );
        client.connect(rpc_peer);
        let subagent_handle = Some(crate::executors::SubagentLiveHandle::Codex(Arc::downgrade(
            &client,
        )));

        tokio::spawn(async move {
            let result = async {
                tokio::time::timeout(std::time::Duration::from_secs(30), client.initialize())
                    .await
                    .map_err(|_| {
                        ExecutorError::Io(std::io::Error::other("Timed out initializing Codex"))
                    })??;
                drop(startup);
                task(client, exit_signal_tx.clone()).await
            }
            .await;

            if let Err(err) = result {
                match &err {
                    ExecutorError::Io(io_err)
                        if io_err.kind() == std::io::ErrorKind::BrokenPipe =>
                    {
                        // Broken pipe likely means the parent process exited, so we can ignore it
                        return;
                    }
                    ExecutorError::AuthRequired(message) => {
                        log_writer
                            .log_raw(&Error::auth_required(message.clone()).raw())
                            .await
                            .ok();
                        exit_signal_tx
                            .send_exit_signal(ExecutorExitResult::Failure)
                            .await;
                        return;
                    }
                    _ => {
                        tracing::error!("Codex spawn error: {}", err);
                        log_writer
                            .log_raw(&Error::launch_error(err.to_string()).raw())
                            .await
                            .ok();
                    }
                }
                exit_signal_tx
                    .send_exit_signal(ExecutorExitResult::Failure)
                    .await;
            }
        });

        Ok(SpawnedChild {
            child,
            exit_signal: Some(exit_signal_rx),
            cancel: Some(cancel),
            subagent_handle,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use futures::StreamExt;
    use serde_json::{Value, json};

    use super::{
        AskForApproval, Codex, CustomModel, ReasoningEffort, SandboxMode, SelectedModel,
        V2SandboxMode, collect_model_pages, fork_params_from, merge_custom_models,
        model_selector_from_live, parse_custom_models, resolve_model, resolve_selected_model,
        resume_params_from, static_model_selector, static_openai_models,
    };
    use crate::{
        env::ExecutionEnv,
        executors::{BaseCodingAgent, StandardCodingAgentExecutor},
        profile::ExecutorConfig,
    };

    const CONFIG_TOML: &str = r#"
model = "gpt-5.6-sol"

[model_providers.sailresearch]
name = "Sail Research"
base_url = "https://api.sailresearch.com/v1"
"#;

    /// Profile files (`<name>.config.toml`), in the order they are read.
    const PROFILES: [&str; 4] = [
        "model = \"moonshotai/Kimi-K3\"\nmodel_provider = \"sailresearch\"\n",
        // Same pair with a different effort: listed once.
        "model = \"moonshotai/Kimi-K3\"\nmodel_provider = \"sailresearch\"\nmodel_reasoning_effort = \"low\"\n",
        // Provider not declared in the base config: the app server can't load it.
        "model = \"llama3\"\nmodel_provider = \"ollama-box\"\n[model_providers.ollama-box]\nbase_url = \"http://box:11434/v1\"\n",
        // No provider: a plain OpenAI model, already in the catalog.
        "model = \"gpt-5.6-sol\"\nmodel_reasoning_effort = \"low\"\n",
    ];

    fn custom() -> Vec<CustomModel> {
        parse_custom_models(CONFIG_TOML, PROFILES)
    }

    #[test]
    fn custom_models_come_from_profiles_on_declared_providers() {
        assert_eq!(
            custom(),
            vec![CustomModel {
                model: "moonshotai/Kimi-K3".to_string(),
                provider_id: "sailresearch".to_string(),
                provider_name: "Sail Research".to_string(),
            }]
        );
    }

    #[test]
    fn merging_custom_models_scopes_the_builtin_catalog() {
        let mut selector = static_openai_models();
        selector.default_model = Some("gpt-5.6-sol".to_string());
        let builtin = selector.models.len();
        merge_custom_models(&mut selector, custom());

        assert_eq!(
            selector.default_model.as_deref(),
            Some("openai/gpt-5.6-sol")
        );
        let provider_ids: Vec<&str> = selector.providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(provider_ids, vec!["openai", "sailresearch"]);
        assert!(
            selector.models[..builtin]
                .iter()
                .all(|m| m.provider_id.as_deref() == Some("openai")),
            "builtin models have to be provider-scoped once a provider exists"
        );

        let kimi = &selector.models[builtin..];
        assert_eq!(kimi.len(), 1);
        assert_eq!(kimi[0].id, "moonshotai/Kimi-K3");
        assert_eq!(kimi[0].provider_id.as_deref(), Some("sailresearch"));
        assert!(!kimi[0].reasoning_options.is_empty());
    }

    #[test]
    fn selector_ids_resolve_to_codex_or_custom_models() {
        let custom = custom();
        let model = |id: &str| SelectedModel::Model(id.to_string());

        assert_eq!(
            resolve_selected_model("gpt-5.6-sol", &custom),
            model("gpt-5.6-sol")
        );
        assert_eq!(
            resolve_selected_model("openai/gpt-5.6-sol-fast", &custom),
            model("gpt-5.6-sol-fast")
        );
        // Split on the first slash only: the model id keeps its own.
        assert_eq!(
            resolve_selected_model("sailresearch/moonshotai/Kimi-K3", &custom),
            SelectedModel::Custom {
                provider_id: "sailresearch".to_string(),
                model: "moonshotai/Kimi-K3".to_string(),
            }
        );
        // A slash inside a model name is not a provider scope.
        assert_eq!(
            resolve_selected_model("moonshotai/Kimi-K3", &custom),
            model("moonshotai/Kimi-K3")
        );
    }

    #[test]
    fn picking_a_custom_model_routes_the_thread_to_its_provider() {
        let codex: Codex = serde_json::from_value(json!({
            // What the selector (or the agents settings form) stores.
            "model": "sailresearch/moonshotai/Kimi-K3",
            "model_reasoning_effort": "high",
        }))
        .unwrap();
        let selected = resolve_selected_model("sailresearch/moonshotai/Kimi-K3", &custom());

        let params = codex.thread_start_params(std::path::Path::new("/tmp"), Some(selected));

        assert_eq!(params.model.as_deref(), Some("moonshotai/Kimi-K3"));
        assert_eq!(params.model_provider.as_deref(), Some("sailresearch"));
        assert_eq!(params.service_tier, None);
        let config = params.config.unwrap_or_default();
        // The app server rejects a `profile` override outright.
        assert!(!config.contains_key("profile"));
        // Sail honours `reasoning.effort`, so the selection rides along.
        assert_eq!(config.get("model_reasoning_effort"), Some(&json!("high")));
    }

    #[test]
    fn picking_an_openai_model_keeps_the_fast_tier_and_effort() {
        let codex: Codex = serde_json::from_value(json!({
            "model": "openai/gpt-5.6-sol-fast",
            "model_reasoning_effort": "high",
        }))
        .unwrap();
        let selected = resolve_selected_model("openai/gpt-5.6-sol-fast", &custom());

        let params = codex.thread_start_params(std::path::Path::new("/tmp"), Some(selected));

        assert_eq!(params.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(params.model_provider, None);
        assert!(params.service_tier.is_some());
        assert_eq!(
            params
                .config
                .and_then(|c| c.get("model_reasoning_effort").cloned()),
            Some(json!("high"))
        );
    }

    #[test]
    fn service_tier_round_trips_through_session_config_and_thread_requests() {
        for (model, selection, expected) in [
            ("test-model", None, None),
            ("test-model", Some(Value::Null), Some(Value::Null)),
            (
                "test-model",
                Some(json!("priority")),
                Some(json!("priority")),
            ),
            (
                "test-model",
                Some(json!("ultrafast")),
                Some(json!("ultrafast")),
            ),
            ("test-model-fast", None, Some(json!("priority"))),
            ("test-model-fast", Some(Value::Null), Some(Value::Null)),
        ] {
            let mut stored = json!({"executor": "CODEX", "model_id": model});
            if let Some(tier) = selection.as_ref() {
                stored["service_tier"] = tier.clone();
            }
            let session: ExecutorConfig = serde_json::from_value(stored.clone()).unwrap();
            assert_eq!(serde_json::to_value(&session).unwrap(), stored);
            let mut codex: Codex =
                serde_json::from_value(json!({"service_tier": "ultrafast"})).unwrap();
            codex.apply_overrides(&session);
            let params = codex.thread_start_params(Path::new("/tmp"), codex.selected_model());
            for request in [
                serde_json::to_value(&params).unwrap(),
                serde_json::to_value(resume_params_from("thread".into(), params.clone())).unwrap(),
                serde_json::to_value(fork_params_from("thread".into(), params)).unwrap(),
            ] {
                assert_eq!(request["model"], "test-model");
                assert_eq!(request.get("serviceTier"), expected.as_ref());
            }
        }
    }

    #[test]
    fn workspace_write_sandbox_can_write_the_scratch_dir() {
        let mut env = ExecutionEnv::new(Default::default(), false, String::new());
        env.insert(workspace_utils::path::SCRATCH_DIR_ENV, "/ws/.vibe-scratch");
        let codex: Codex = serde_json::from_value(json!({})).unwrap();
        let params = codex.build_thread_start_params(std::path::Path::new("/ws/repo"), &env);
        assert_eq!(
            params
                .config
                .as_ref()
                .and_then(|c| c.get("sandbox_workspace_write.writable_roots")),
            Some(&json!(["/ws/.vibe-scratch"]))
        );

        let full: Codex =
            serde_json::from_value(json!({ "sandbox": "danger-full-access" })).unwrap();
        let params = full.build_thread_start_params(std::path::Path::new("/ws/repo"), &env);
        assert!(
            params
                .config
                .is_none_or(|c| !c.contains_key("sandbox_workspace_write.writable_roots"))
        );
    }

    #[test]
    fn workspace_write_sandbox_opens_the_network_for_the_cli() {
        let codex: Codex = serde_json::from_value(json!({})).unwrap();
        let params = codex.thread_start_params(std::path::Path::new("/tmp"), None);
        assert_eq!(params.sandbox, Some(V2SandboxMode::WorkspaceWrite));
        assert_eq!(
            params
                .config
                .as_ref()
                .and_then(|c| c.get("sandbox_workspace_write.network_access")),
            Some(&json!(true))
        );

        let read_only: Codex = serde_json::from_value(json!({ "sandbox": "read-only" })).unwrap();
        let params = read_only.thread_start_params(std::path::Path::new("/tmp"), None);
        assert!(
            params
                .config
                .map(|c| !c.contains_key("sandbox_workspace_write.network_access"))
                .unwrap_or(true)
        );
    }

    #[test]
    fn session_rules_follow_profile_developer_instructions_into_forks() {
        let codex: Codex =
            serde_json::from_value(json!({ "developer_instructions": "Profile rules" })).unwrap();
        let mut env = ExecutionEnv::new(Default::default(), false, String::new());
        let cwd = std::path::Path::new("/tmp");
        assert_eq!(
            codex
                .build_thread_start_params(cwd, &env)
                .developer_instructions
                .as_deref(),
            Some("Profile rules")
        );
        env.system_instructions = Some("[Artifacts]".into());
        let params = codex.build_thread_start_params(cwd, &env);
        assert_eq!(
            params.developer_instructions.as_deref(),
            Some("Profile rules\n\n[Artifacts]")
        );
        // Follow-up turns resume or fork the thread with the same instructions.
        assert_eq!(
            super::resume_params_from("thread-1".into(), params.clone())
                .developer_instructions
                .as_deref(),
            Some("Profile rules\n\n[Artifacts]")
        );
        assert_eq!(
            super::fork_params_from("thread-1".into(), params)
                .developer_instructions
                .as_deref(),
            Some("Profile rules\n\n[Artifacts]")
        );
    }

    #[test]
    fn continuing_a_thread_excludes_deprecated_full_history_hydration() {
        let params = codex_app_server_protocol::ThreadStartParams::default();
        let fork = super::fork_params_from("thread-1".to_string(), params.clone());
        let resume = super::resume_params_from("thread-1".to_string(), params);

        assert!(fork.exclude_turns);
        assert_eq!(serde_json::to_value(fork).unwrap()["excludeTurns"], true);
        assert!(resume.exclude_turns);
        assert_eq!(serde_json::to_value(resume).unwrap()["excludeTurns"], true);
    }

    /// `thread` as `codex app-server` 0.166 reports it, fields newer than the
    /// pinned protocol included.
    #[cfg(unix)]
    fn thread_json(id: &str, forked_from: Option<&str>) -> serde_json::Value {
        json!({
            "id": id,
            "environments": [{
                "environmentId": "local",
                "cwd": "/tmp/project",
                "runtimeWorkspaceRoots": ["/tmp/project"]
            }],
            "extra": null,
            "sessionId": id,
            "forkedFromId": forked_from,
            "parentThreadId": null,
            "preview": "Test prompt",
            "ephemeral": false,
            "section": null,
            "sectionEnteredAt": null,
            "projectId": null,
            "historyMode": "paginated",
            "modelProvider": "openai",
            "model": "test-model",
            "reasoningEffort": "low",
            "createdAt": 1700000000,
            "updatedAt": 1700000100,
            "recencyAt": 1700000100,
            "status": {"type": "idle"},
            "path": "/tmp/codex-home/sessions/rollout-test.jsonl",
            "cwd": "/tmp/project",
            "cliVersion": "0.166.0",
            "originator": "vibe-codex-executor",
            "source": "vscode",
            "canAcceptDirectInput": true,
            "threadSource": null,
            "agentNickname": null,
            "agentRole": null,
            "gitInfo": null,
            "name": null,
            "daybreakEnabled": null,
            "turns": []
        })
    }

    /// The body `thread/start`, `thread/resume` and `thread/fork` answer with.
    #[cfg(unix)]
    fn session_json(id: &str, forked_from: Option<&str>) -> serde_json::Value {
        json!({
            "thread": thread_json(id, forked_from),
            "model": "test-model",
            "modelProvider": "openai",
            "serviceTier": null,
            "disabledPluginIds": [],
            "cwd": "/tmp/project",
            "runtimeWorkspaceRoots": ["/tmp/project"],
            "instructionSources": [],
            "approvalPolicy": "never",
            "approvalsReviewer": "user",
            "sandbox": {"type": "dangerFullAccess"},
            "activePermissionProfile": null,
            "reasoningEffort": "low",
            "collaborationMode": {
                "mode": "default",
                "settings": {
                    "model": "test-model",
                    "reasoning_effort": "low",
                    "developer_instructions": null
                }
            },
            "multiAgentMode": "explicitRequestOnly",
            "initialTurnsPage": null,
            "turnsBackwardsCursor": null,
            "itemsBackwardsCursor": null
        })
    }

    #[cfg(unix)]
    fn result(value: serde_json::Value) -> String {
        format!("\"result\":{value}")
    }

    #[cfg(unix)]
    fn refusal(message: &str) -> String {
        format!("\"error\":{}", json!({"code": -32600, "message": message}))
    }

    /// Answers `initialize`, then each request with the next scripted reply,
    /// echoing the request to stderr.
    #[cfg(unix)]
    const SCRIPTED_APP_SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"userAgent":"fake","codexHome":"/tmp","platformFamily":"unix","platformOs":"test"}}\n' "$id" ;;
    *'"method":"initialized"'*) ;;
    *)
      printf '%s\n' "$line" >&2
      printf '{"id":%s,%s}\n' "$id" "$1"
      shift ;;
  esac
done
"#;

    /// Runs [`super::continue_thread`] on thread `tip` against an app server
    /// that gives `replies` in order. Returns the thread it continues on and
    /// the requests it took to get there.
    #[cfg(unix)]
    async fn continue_against(
        replies: Vec<String>,
        discard_from_turn: Option<&str>,
    ) -> (String, Vec<serde_json::Value>) {
        use std::time::Duration;

        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            time::timeout,
        };

        use crate::command::CommandParts;

        let codex: Codex =
            serde_json::from_value(json!({ "developer_instructions": "Profile rules" })).unwrap();
        let env = ExecutionEnv::new(Default::default(), false, String::new());
        let params = codex.build_thread_start_params(std::path::Path::new("/tmp/project"), &env);
        let discard_from_turn = discard_from_turn.map(str::to_string);
        let expected_requests = replies.len();
        let mut args = vec![
            "-c".to_string(),
            SCRIPTED_APP_SERVER.to_string(),
            "fake".into(),
        ];
        args.extend(replies);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut spawned = codex
            .spawn_app_server(
                &std::env::temp_dir(),
                CommandParts::new("sh".into(), args),
                &env,
                move |client, _| async move {
                    let continued =
                        super::continue_thread(&client, "tip".into(), discard_from_turn, params)
                            .await;
                    let _ = tx.send(continued.map(|(thread_id, _model)| thread_id));
                    Ok(())
                },
            )
            .await
            .unwrap();
        let thread_id = timeout(Duration::from_secs(10), rx)
            .await
            .expect("continue_thread finished")
            .unwrap()
            .unwrap();
        let mut stderr = BufReader::new(spawned.child.inner().stderr.take().unwrap()).lines();
        let mut requests = Vec::new();
        for _ in 0..expected_requests {
            let line = timeout(Duration::from_secs(5), stderr.next_line())
                .await
                .expect("every scripted reply answers a request")
                .unwrap()
                .unwrap();
            requests.push(serde_json::from_str(&line).unwrap());
        }
        spawned.child.kill().await.unwrap();
        (thread_id, requests)
    }

    #[cfg(unix)]
    fn methods(requests: &[serde_json::Value]) -> Vec<&str> {
        requests
            .iter()
            .map(|request| request["method"].as_str().unwrap())
            .collect()
    }

    /// The whole point: a follow-up stays on its thread, so the lineage Codex
    /// has to walk on the next start does not grow with the session.
    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_resumes_its_thread_in_place() {
        let (thread_id, requests) = continue_against(
            vec![
                result(json!({ "thread": thread_json("tip", Some("root")) })),
                result(json!({ "thread": thread_json("root", None) })),
                result(json!({"config":{"service_tier":"ultrafast"}, "origins":{}})),
                result(session_json("tip", Some("root"))),
            ],
            None,
        )
        .await;

        assert_eq!(thread_id, "tip");
        assert_eq!(
            methods(&requests),
            ["thread/read", "thread/read", "config/read", "thread/resume"]
        );
        let resume = &requests[3]["params"];
        assert!(resume.get("serviceTier").is_none());
        assert_eq!(resume["config"]["service_tier"], "ultrafast");
        assert_eq!(resume["threadId"], "tip");
        assert_eq!(resume["excludeTurns"], true);
        assert_eq!(resume["cwd"], "/tmp/project");
        assert_eq!(resume["developerInstructions"], "Profile rules");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unavailable_host_config_forks_with_the_host_default() {
        let (thread_id, requests) = continue_against(
            vec![
                result(json!({ "thread": thread_json("tip", None) })),
                refusal("configuration unavailable"),
                result(session_json("forked", Some("tip"))),
            ],
            None,
        )
        .await;
        assert_eq!(thread_id, "forked");
        assert_eq!(
            methods(&requests),
            ["thread/read", "config/read", "thread/fork"]
        );
        assert!(requests[2]["params"].get("serviceTier").is_none());
    }

    /// Lineages built by earlier builds (one fork per turn) are too deep to
    /// reload: the session moves to a new thread and the agent is told where
    /// the earlier turns went.
    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_starts_over_from_a_deep_lineage() {
        let mut replies: Vec<String> = (0..super::MAX_RESUMED_LINEAGE)
            .map(|depth| {
                let id = if depth == 0 {
                    "tip".to_string()
                } else {
                    format!("ancestor-{depth}")
                };
                let parent = format!("ancestor-{}", depth + 1);
                result(json!({ "thread": thread_json(&id, Some(&parent)) }))
            })
            .collect();
        replies.push(result(session_json("fresh", None)));
        let (thread_id, requests) = continue_against(replies, Some("dropped-turn")).await;

        assert_eq!(thread_id, "fresh");
        let methods = methods(&requests);
        assert_eq!(methods.len(), super::MAX_RESUMED_LINEAGE + 1);
        assert!(
            methods[..super::MAX_RESUMED_LINEAGE]
                .iter()
                .all(|method| *method == "thread/read")
        );
        assert_eq!(methods[super::MAX_RESUMED_LINEAGE], "thread/start");
        let start = &requests[super::MAX_RESUMED_LINEAGE]["params"];
        let instructions = start["developerInstructions"].as_str().unwrap();
        assert!(instructions.starts_with("Profile rules\n\n"));
        assert!(instructions.contains("continues Codex thread tip"));
        assert!(instructions.contains("vk session log"));
    }

    /// After a reset the thread still holds the dropped turns: the follow-up
    /// branches off just before the first of them.
    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_after_a_reset_forks_before_the_dropped_turns() {
        let (thread_id, requests) = continue_against(
            vec![
                result(json!({ "thread": thread_json("tip", None) })),
                result(session_json("branch", Some("tip"))),
            ],
            Some("dropped-turn"),
        )
        .await;

        assert_eq!(thread_id, "branch");
        assert_eq!(methods(&requests), ["thread/read", "thread/fork"]);
        assert_eq!(requests[1]["params"]["threadId"], "tip");
        assert_eq!(requests[1]["params"]["beforeTurnId"], "dropped-turn");
    }

    /// Codex refuses a second writer on a thread, e.g. while an orphaned app
    /// server still holds it. A fork reads the thread without owning it.
    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_forks_when_the_thread_cannot_be_resumed() {
        let (thread_id, requests) = continue_against(
            vec![
                result(json!({ "thread": thread_json("tip", None) })),
                result(json!({"config":{}, "origins":{}})),
                refusal("thread tip already has an active writer"),
                result(session_json("forked", Some("tip"))),
            ],
            None,
        )
        .await;

        assert_eq!(thread_id, "forked");
        assert_eq!(
            methods(&requests),
            ["thread/read", "config/read", "thread/resume", "thread/fork"]
        );
        assert!(
            requests[3]["params"]
                .get("beforeTurnId")
                .is_none_or(serde_json::Value::is_null)
        );
    }

    /// A cut Codex cannot make must not strand the session.
    #[cfg(unix)]
    #[tokio::test]
    async fn follow_up_continues_when_the_dropped_turn_cannot_be_cut() {
        let (thread_id, requests) = continue_against(
            vec![
                result(json!({ "thread": thread_json("tip", None) })),
                refusal("turn dropped-turn not found"),
                result(json!({"config":{}, "origins":{}})),
                result(session_json("tip", None)),
            ],
            Some("dropped-turn"),
        )
        .await;

        assert_eq!(thread_id, "tip");
        assert_eq!(
            methods(&requests),
            ["thread/read", "thread/fork", "config/read", "thread/resume"]
        );
    }

    #[test]
    fn applies_per_run_sandbox_override() {
        let mut codex: Codex = serde_json::from_value(json!({})).unwrap();
        let mut config = ExecutorConfig::new(BaseCodingAgent::Codex);
        config.sandbox_policy = Some(SandboxMode::ReadOnly);

        codex.apply_overrides(&config);

        assert_eq!(codex.sandbox, Some(SandboxMode::ReadOnly));
    }

    fn live_model(value: serde_json::Value) -> codex_app_server_protocol::Model {
        let mut base = json!({
            "id": "gpt-test",
            "model": "gpt-test",
            "upgrade": null,
            "upgradeInfo": null,
            "availabilityNux": null,
            "displayName": "GPT Test",
            "description": "",
            "hidden": false,
            "supportedReasoningEfforts": [
                {"reasoningEffort": "low", "description": ""},
                {"reasoningEffort": "high", "description": ""}
            ],
            "defaultReasoningEffort": "high",
            "isDefault": false
        });
        base.as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn live_models_map_to_selector_config() {
        let models = vec![
            live_model(json!({
                "id": "gpt-5.6-sol",
                "model": "gpt-5.6-sol",
                "displayName": "GPT-5.6-Sol",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "low", "description": ""},
                    {"reasoningEffort": "medium", "description": ""},
                    {"reasoningEffort": "ultra", "description": ""}
                ],
                "defaultReasoningEffort": "low",
                "additionalSpeedTiers": ["fast", "ultrafast"],
                "serviceTiers": [{"id": "priority", "name": "Priority", "description": ""}],
                "isDefault": true
            })),
            live_model(json!({
                "id": "gpt-5.4-mini",
                "model": "gpt-5.4-mini",
                "displayName": "GPT-5.4-Mini"
            })),
            live_model(json!({"id": "secret", "model": "secret", "hidden": true})),
        ];

        let config = model_selector_from_live(&models).unwrap();
        assert_eq!(config.default_model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(config.models.len(), 2, "hidden models are filtered out");
        assert!(
            config.providers.is_empty(),
            "the live catalog stays unscoped; the caller merges ~/.codex/config.toml in"
        );
        assert!(
            config
                .permissions
                .contains(&crate::model_selector::PermissionPolicy::DontAsk)
        );

        let sol = &config.models[0];
        assert_eq!(sol.name, "GPT-5.6-Sol");
        assert_eq!(
            sol.service_tiers
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["priority", "ultrafast"]
        );
        assert_eq!(
            sol.reasoning_options
                .iter()
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>(),
            vec!["low", "medium", "ultra"]
        );
        assert!(
            sol.reasoning_options
                .iter()
                .find(|o| o.id == "low")
                .unwrap()
                .is_default,
            "live default reasoning effort wins over the static 'high' default"
        );

        let mini = &config.models[1];
        assert!(mini.service_tiers.is_empty());
    }

    #[test]
    fn paid_followup_tier_must_be_advertised_for_the_selected_model() {
        let models = vec![
            live_model(json!({"model": "synthetic-sol", "additionalSpeedTiers": ["fast"]})),
            live_model(json!({"model": "synthetic-other", "additionalSpeedTiers": ["ultrafast"]})),
        ];
        assert!(super::validate_advertised_tier(&models, "synthetic-sol", "priority").is_ok());
        assert!(super::validate_advertised_tier(&models, "synthetic-sol", "ultrafast").is_err());
    }

    #[test]
    fn live_models_fall_back_when_empty_or_hidden() {
        assert!(model_selector_from_live(&[]).is_none());
        let hidden = vec![live_model(json!({"hidden": true}))];
        assert!(model_selector_from_live(&hidden).is_none());
    }

    #[tokio::test]
    async fn model_list_follows_pagination_cursor() {
        let mut cursors = Vec::new();
        let mut pages = std::collections::VecDeque::from([
            Ok(codex_app_server_protocol::ModelListResponse {
                data: vec![live_model(json!({"model": "first"}))],
                next_cursor: Some("page-2".to_string()),
            }),
            Ok(codex_app_server_protocol::ModelListResponse {
                data: vec![live_model(json!({"model": "second"}))],
                next_cursor: None,
            }),
        ]);

        let models = collect_model_pages(|cursor| {
            cursors.push(cursor);
            std::future::ready(pages.pop_front().unwrap())
        })
        .await
        .unwrap();

        assert_eq!(cursors, vec![None, Some("page-2".to_string())]);
        assert_eq!(
            models
                .iter()
                .map(|model| model.model.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );
    }

    #[tokio::test]
    async fn discover_options_falls_back_to_static_on_probe_failure() {
        // `false` exits immediately, so the app-server probe fails fast.
        let codex: Codex =
            serde_json::from_value(json!({"base_command_override": "false"})).unwrap();

        let stream = codex.discover_options(None, None).await.unwrap();
        let patches: Vec<serde_json::Value> = stream
            .map(|p| serde_json::to_value(&p).unwrap())
            .collect()
            .await;

        let initial = &patches[0][0];
        assert_eq!(initial["path"], "/options");
        let models = initial["value"]["model_selector"]["models"]
            .as_array()
            .unwrap();
        assert_eq!(models.len(), static_model_selector().models.len());
        assert_eq!(initial["value"]["loading_models"], true);

        let last = patches.last().unwrap();
        assert_eq!(last[0]["path"], "/options/loading_models");
        assert_eq!(last[0]["value"], false);
        assert!(
            !patches
                .iter()
                .any(|p| p[0]["path"] == "/options/model_selector/models"),
            "no live model patch on probe failure"
        );
    }

    #[tokio::test]
    async fn discover_options_preserves_cache_on_probe_failure() {
        use crate::{
            executor_discovery::ExecutorConfigCacheKey,
            executors::{BaseCodingAgent, utils::executor_options_cache},
        };

        let codex: Codex = serde_json::from_value(
            json!({"base_command_override": "missing-codex-cache-fallback-test"}),
        )
        .unwrap();
        let cache_key = ExecutorConfigCacheKey::new(
            None,
            serde_json::to_string(&codex.cmd).unwrap(),
            BaseCodingAgent::Codex,
        );
        let mut cached = super::static_discovered_options();
        cached.model_selector.models[0].id = "cached-model".to_string();
        // Expired: still the provisional catalog, but the probe must re-run.
        executor_options_cache().put_expired(cache_key, cached);

        let patches: Vec<serde_json::Value> = codex
            .discover_options(None, None)
            .await
            .unwrap()
            .map(|patch| serde_json::to_value(patch).unwrap())
            .collect()
            .await;

        assert_eq!(
            patches[0][0]["value"]["model_selector"]["models"][0]["id"],
            "cached-model"
        );
        assert!(
            !patches
                .iter()
                .any(|patch| patch[0]["path"] == "/options/model_selector/models")
        );
    }

    #[test]
    fn legacy_on_failure_approval_migrates_to_on_request() {
        assert_eq!(
            serde_json::from_str::<AskForApproval>("\"on-failure\"").unwrap(),
            AskForApproval::OnRequest
        );
    }

    #[test]
    fn decodes_sub_agent_activity_from_thread_history() {
        let item =
            serde_json::from_value::<codex_app_server_protocol::ThreadItem>(serde_json::json!({
                "type": "subAgentActivity",
                "id": "activity-1",
                "kind": "started",
                "agentThreadId": "thread-1",
                "agentPath": "/root/worker"
            }))
            .unwrap();

        assert!(matches!(
            item,
            codex_app_server_protocol::ThreadItem::SubAgentActivity { .. }
        ));
    }

    #[test]
    fn decodes_function_call_output_from_thread_history() {
        let item =
            serde_json::from_value::<codex_app_server_protocol::ThreadItem>(serde_json::json!({
                "type": "functionCallOutput",
                "id": "output-1",
                "name": "send_message",
                "namespace": "collaboration",
                "output": "delivered"
            }))
            .unwrap();

        assert!(matches!(
            item,
            codex_app_server_protocol::ThreadItem::FunctionCallOutput { .. }
        ));
    }

    #[test]
    fn resolve_model_detects_fast_suffix() {
        assert_eq!(resolve_model(Some("gpt-5.5-fast")), (Some("gpt-5.5"), true));
        assert_eq!(resolve_model(Some("gpt-5.4-fast")), (Some("gpt-5.4"), true));
        assert_eq!(
            resolve_model(Some("gpt-5.6-luna-fast")),
            (Some("gpt-5.6-luna"), true)
        );
    }

    #[test]
    fn resolve_model_leaves_non_fast_models_unchanged() {
        assert_eq!(resolve_model(Some("gpt-5.5")), (Some("gpt-5.5"), false));
        assert_eq!(
            resolve_model(Some("gpt-5.4-mini")),
            (Some("gpt-5.4-mini"), false)
        );
        assert_eq!(resolve_model(None), (None, false));
    }

    #[test]
    fn reasoning_effort_parses_latest_codex_values() {
        for effort in [
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "future-effort",
        ] {
            assert_eq!(effort.parse::<ReasoningEffort>().unwrap().as_str(), effort);
        }
        assert!("".parse::<ReasoningEffort>().is_err());
    }

    /// Answers `initialize` and `turn/start`, then completes that turn once
    /// `turn/interrupt` arrives, and stays alive like the real app server.
    #[cfg(unix)]
    const FAKE_APP_SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"userAgent":"fake","codexHome":"/tmp","platformFamily":"unix","platformOs":"test"}}\n' "$id" ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"u","items":[],"status":"inProgress","error":null}}}\n' "$id" ;;
    *'"method":"turn/interrupt"'*)
      printf '{"id":%s,"result":{}}\n' "$id"
      echo '{"method":"item/completed","params":{"threadId":"t","turnId":"u","item":{"type":"agentMessage","id":"m","text":"FINAL_ANSWER"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","items":[],"status":"completed","error":null}}}' ;;
  esac
done
"#;

    /// The container holds the live handle until finalization ends, after the
    /// output drain. Holding it must not keep the stdout pipe open, or queued
    /// follow-ups wait for the drain timeout after every Codex turn.
    #[cfg(unix)]
    #[tokio::test]
    async fn finished_app_server_reaches_stdout_eof_while_live_handle_is_held() {
        use std::time::Duration;

        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            time::timeout,
        };

        use crate::{command::CommandParts, executors::SubagentLiveHandle};

        let codex: Codex = serde_json::from_value(json!({})).unwrap();
        let env = ExecutionEnv::new(Default::default(), false, String::new());
        let mut spawned = codex
            .spawn_app_server(
                &std::env::temp_dir(),
                CommandParts::new("sh".into(), vec!["-c".into(), FAKE_APP_SERVER.into()]),
                &env,
                |client, _| async move {
                    client
                        .turn_start_with_mode("t".into(), vec![], None)
                        .await
                        .map(drop)
                },
            )
            .await
            .unwrap();
        let handle = spawned.subagent_handle.take();
        let Some(SubagentLiveHandle::Codex(client)) = &handle else {
            panic!("Codex must expose a live handle");
        };
        let mut lines = BufReader::new(spawned.child.inner().stdout.take().unwrap()).lines();
        // The turn/start response is logged once its turn id is recorded.
        timeout(Duration::from_secs(10), async {
            while !lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("inProgress")
            {}
        })
        .await
        .expect("turn/start response");

        // Subagent control still reaches the running app server.
        client
            .upgrade()
            .expect("client is live while the app server runs")
            .turn_interrupt("t".into())
            .await
            .unwrap();

        // Exit monitor order: exit signal, kill the group, then drain stdout.
        timeout(Duration::from_secs(10), spawned.exit_signal.take().unwrap())
            .await
            .expect("exit signal")
            .unwrap();
        spawned.child.kill().await.unwrap();
        let mut rest = Vec::new();
        timeout(Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                rest.push(line);
            }
        })
        .await
        .expect("stdout must reach EOF while the live handle is still held");

        assert!(rest.iter().any(|line| line.contains("FINAL_ANSWER")));
        assert!(rest.last().unwrap().contains("turn/completed"));
        assert!(client.upgrade().is_none());
        drop(handle);
    }
}
