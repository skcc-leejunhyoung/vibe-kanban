//! Google Antigravity CLI (`agy`) through its ACP server, `agy acp`.
//!
//! Each follow-up continues in a fork of the session it resumes, so every turn
//! keeps an Antigravity conversation of its own and a rewind continues from
//! the turn it returns to.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use agent_client_protocol::{self as proto, Agent as _};
use async_trait::async_trait;
use derivative::Derivative;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};
use ts_rs::TS;
use workspace_utils::msg_store::MsgStore;

use super::{
    AppendPrompt, AvailabilityInfo, BaseCodingAgent, ExecutorError, SpawnedChild,
    StandardCodingAgentExecutor,
    acp::{
        self, AcpAgentHarness, AcpClient,
        harness::{NativeAgent, SessionSelectors, native_error, select_values},
    },
    utils,
};
use crate::{
    approvals::ExecutorApprovalService,
    command::{CmdOverrides, CommandBuilder, CommandParts, apply_overrides},
    env::ExecutionEnv,
    executor_discovery::ExecutorDiscoveredOptions,
    logs::utils::patch,
    model_selector::{AgentInfo, ModelInfo, PermissionPolicy, ReasoningOption},
    profile::ExecutorConfig,
    usage::AgentUsageWindow,
};

const INSTALL: &str = "Install the Antigravity CLI on the execution host (on macOS: brew install --cask antigravity-cli), then run agy once and sign in.";
const LOGIN: &str = "Antigravity needs a sign-in. Run agy on the execution host and choose Log in with Google, or run agy acp --login.";
const PLAN_MODE: &str = "plan";
const DEFAULT_MODE: &str = "default";

pub(super) const AGENT: NativeAgent = NativeAgent {
    name: "Antigravity",
    login: LOGIN,
    fork_follow_ups: true,
    program: "agy",
    update: "Update the Antigravity CLI (on macOS: brew upgrade --cask antigravity-cli).",
    pi: false,
};

#[derive(Derivative, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[derivative(Debug, PartialEq)]
pub struct Antigravity {
    #[serde(default)]
    pub append_prompt: AppendPrompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Thought level, as the session's thought-level option names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// A custom agent from `agy agents`, passed as `--agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Approve tool permission requests without asking.
    #[serde(default)]
    pub auto_approve: bool,
    /// Also cancel the agent's questions to the user (unattended runs).
    #[serde(default)]
    pub dont_ask: bool,
    /// Run in Antigravity's plan mode.
    #[serde(default)]
    pub plan: bool,
    #[serde(flatten)]
    pub cmd: CmdOverrides,
    #[serde(skip)]
    #[ts(skip)]
    #[derivative(Debug = "ignore", PartialEq = "ignore")]
    pub approvals: Option<Arc<dyn ExecutorApprovalService>>,
}

impl Antigravity {
    fn command(&self) -> Result<CommandParts, ExecutorError> {
        let mut builder = CommandBuilder::new("agy acp");
        if let Some(agent) = &self.agent {
            builder = builder.extend_params(["--agent", agent.as_str()]);
        }
        Ok(apply_overrides(builder, &self.cmd)?.build_initial()?)
    }

    async fn checked_command(&self) -> Result<CommandParts, ExecutorError> {
        let (program, args) = self
            .command()?
            .into_resolved()
            .await
            .map_err(|e| utils::installation_error(e, INSTALL))?;
        Ok(CommandParts::new(
            program.to_string_lossy().into_owned(),
            args,
        ))
    }

    async fn run(
        &self,
        cwd: &Path,
        prompt: &str,
        session_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command = self.checked_command().await?;
        let mut harness = AcpAgentHarness::new()
            .with_native_agent(AGENT)
            .with_auto_approved_tools(self.auto_approve);
        if let Some(model) = &self.model {
            harness = harness.with_model(model);
        }
        if let Some(reasoning) = self
            .reasoning
            .clone()
            .or_else(|| self.default_thought_level())
        {
            harness = harness.with_reasoning(reasoning);
        }
        // Every policy names its mode, so `agentMode` in the user's agy settings
        // cannot change it. Default mode asks before edits and commands; Auto
        // and Don't Ask approve what it asks, so agy's deny rules still apply.
        harness = harness.with_mode(if self.plan { PLAN_MODE } else { DEFAULT_MODE });
        let approvals = if self.dont_ask {
            None
        } else {
            Some(
                self.approvals
                    .clone()
                    .ok_or(crate::approvals::ExecutorApprovalError::ServiceUnavailable)?,
            )
        };
        // Antigravity runs its commands from the prompt text, which must stay exact.
        let prompt = if utils::parse_slash_command::<utils::SlashCommandCall<'_>>(prompt).is_some()
        {
            prompt.to_owned()
        } else {
            self.append_prompt.combine_prompt(prompt)
        };
        match session_id {
            Some(id) => {
                harness
                    .spawn_follow_up_with_command(
                        cwd, prompt, id, command, env, &self.cmd, approvals,
                    )
                    .await
            }
            None => {
                harness
                    .spawn_with_command(cwd, prompt, command, env, &self.cmd, approvals)
                    .await
            }
        }
    }

    /// Starts `agy acp`, opens a session and reads what it offers: models
    /// with each one's thought levels, modes and commands.
    async fn discover(&self, cwd: PathBuf) -> Result<Discovered, ExecutorError> {
        // Discoveries share the remembered session, so one runs at a time.
        static DISCOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _running = DISCOVERY.lock().await;
        let env = ExecutionEnv::new(Default::default(), false, String::new());
        let (program, args) = self.checked_command().await?.into_resolved().await?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(&cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        env.with_profile(&self.cmd).apply_to_command(&mut command);
        let mut child = command.spawn().map_err(ExecutorError::Io)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(ExecutorError::Io)?;
            tokio::task::LocalSet::new().block_on(&rt, async move {
                let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                let client = AcpClient::new(events, None, CancellationToken::new());
                let (conn, io) = proto::ClientSideConnection::new(
                    client,
                    stdin.compat_write(),
                    stdout.compat(),
                    |task| {
                        tokio::task::spawn_local(task);
                    },
                );
                let driver = tokio::task::spawn_local(io);
                let result = tokio::time::timeout(Duration::from_secs(30), async {
                    let initialized = conn
                        .initialize(proto::InitializeRequest::new(proto::ProtocolVersion::V1))
                        .await
                        .map_err(|e| native_error(&AGENT, "initialization", e))?;
                    // Every new session stays in the user's Antigravity history, so
                    // discovery reopens the one it created before.
                    let resumed = match remembered_session() {
                        Some((id, default_model))
                            if initialized
                                .agent_capabilities
                                .session_capabilities
                                .resume
                                .is_some() =>
                        {
                            conn.resume_session(proto::ResumeSessionRequest::new(
                                id.clone(),
                                cwd.clone(),
                            ))
                            .await
                            .ok()
                            .map(|resumed| {
                                (
                                    proto::SessionId::new(id),
                                    SessionSelectors::from_parts(
                                        resumed.modes,
                                        resumed.models,
                                        resumed.config_options,
                                    ),
                                    default_model,
                                )
                            })
                        }
                        _ => None,
                    };
                    let (session_id, selectors, default_model) = match resumed {
                        Some(resumed) => resumed,
                        None => {
                            let created = conn
                                .new_session(proto::NewSessionRequest::new(cwd))
                                .await
                                .map_err(|e| native_error(&AGENT, "model discovery", e))?;
                            let selectors = SessionSelectors::from_parts(
                                created.modes,
                                created.models,
                                created.config_options,
                            );
                            // A new session starts on the user's default model;
                            // discovery later leaves it on whichever it probed.
                            let default_model = Discovered::read(&selectors).default_model;
                            remember_session(&created.session_id, default_model.as_deref());
                            (created.session_id, selectors, default_model)
                        }
                    };
                    let mut discovered = Discovered::read(&selectors);
                    discovered.default_model = default_model;
                    // Each model's thought levels, as the session reports them once
                    // the model is selected.
                    if let Some(model_option) =
                        selectors.option(proto::SessionConfigOptionCategory::Model)
                    {
                        for model in &mut discovered.models {
                            if model.reasoning_options.is_empty()
                                && let Ok(response) = conn
                                    .set_session_config_option(
                                        proto::SetSessionConfigOptionRequest::new(
                                            session_id.clone(),
                                            model_option.id.clone(),
                                            model.id.clone(),
                                        ),
                                    )
                                    .await
                            {
                                let selectors = SessionSelectors::from_parts(
                                    None,
                                    None,
                                    Some(response.config_options),
                                );
                                model.reasoning_options = thought_levels(&selectors);
                            }
                        }
                    }
                    // The command list follows the session's creation or resumption.
                    discovered.commands = tokio::time::timeout(Duration::from_secs(2), async {
                        while let Some(event) = receiver.recv().await {
                            if let acp::AcpEvent::Other(proto::SessionNotification {
                                update: proto::SessionUpdate::AvailableCommandsUpdate(update),
                                ..
                            }) = event
                            {
                                return update.available_commands;
                            }
                        }
                        Vec::new()
                    })
                    .await
                    .unwrap_or_default();
                    Ok::<_, ExecutorError>(discovered)
                })
                .await;
                // Closing its input lets agy finish writing and exit.
                driver.abort();
                let _ = driver.await;
                if tokio::time::timeout(Duration::from_secs(3), child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
                result.map_err(|_| {
                    utils::agent_error(
                        "Antigravity model discovery timed out. Check the agy installation and sign-in.",
                    )
                })?
            })
        })
        .await
        .map_err(|_| utils::agent_error("Antigravity model discovery exited unexpectedly."))?
    }
}

/// Where discovery remembers the session it reopens.
fn discovery_session_file() -> PathBuf {
    workspace_utils::cache_dir().join("antigravity-discovery-session")
}

/// The remembered session and the model it started on, the user's default.
/// ponytail: a default changed later in agy's settings shows once this file
/// is deleted.
fn remembered_session() -> Option<(String, Option<String>)> {
    let text = std::fs::read_to_string(discovery_session_file()).ok()?;
    let mut lines = text.lines().map(str::trim);
    let id = lines.next().filter(|id| !id.is_empty())?.to_owned();
    let model = lines
        .next()
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    Some((id, model))
}

fn remember_session(id: &proto::SessionId, default_model: Option<&str>) {
    let file = discovery_session_file();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Written whole, so a concurrent reader never sees an empty file.
    let staged = file.with_extension("tmp");
    if std::fs::write(
        &staged,
        format!("{}\n{}\n", id.0, default_model.unwrap_or("")),
    )
    .is_ok()
    {
        let _ = std::fs::rename(staged, file);
    }
}

/// What a session offered.
struct Discovered {
    models: Vec<ModelInfo>,
    default_model: Option<String>,
    plan: bool,
    commands: Vec<proto::AvailableCommand>,
}

impl Discovered {
    fn read(selectors: &SessionSelectors) -> Self {
        let current_levels = thought_levels(selectors);
        let (models, default_model) =
            match selectors.option(proto::SessionConfigOptionCategory::Model) {
                Some(option) => {
                    let current = match &option.kind {
                        proto::SessionConfigKind::Select(select) => {
                            Some(select.current_value.0.to_string())
                        }
                        _ => None,
                    };
                    let models = select_values(option)
                        .into_iter()
                        .map(|(value, name)| ModelInfo {
                            id: value,
                            name,
                            provider_id: None,
                            reasoning_options: vec![],
                            service_tiers: Vec::new(),
                        })
                        .collect();
                    (models, current)
                }
                None => match &selectors.models {
                    Some(state) => (
                        state
                            .available_models
                            .iter()
                            .map(|model| ModelInfo {
                                id: model.model_id.0.to_string(),
                                name: model.name.clone(),
                                provider_id: None,
                                // Only the selected model's levels are known here.
                                reasoning_options: if model.model_id == state.current_model_id {
                                    current_levels.clone()
                                } else {
                                    vec![]
                                },
                                service_tiers: Vec::new(),
                            })
                            .collect(),
                        Some(state.current_model_id.0.to_string()),
                    ),
                    None => (vec![], None),
                },
            };
        let plan = match selectors.option(proto::SessionConfigOptionCategory::Mode) {
            Some(option) => select_values(option)
                .iter()
                .any(|(value, _)| value == PLAN_MODE),
            None => selectors.modes.as_ref().is_some_and(|modes| {
                modes
                    .available_modes
                    .iter()
                    .any(|mode| &*mode.id.0 == PLAN_MODE)
            }),
        };
        Self {
            models,
            default_model,
            plan,
            commands: Vec::new(),
        }
    }
}

fn thought_levels(selectors: &SessionSelectors) -> Vec<ReasoningOption> {
    let Some(option) = selectors.option(proto::SessionConfigOptionCategory::ThoughtLevel) else {
        return Vec::new();
    };
    let proto::SessionConfigKind::Select(select) = &option.kind else {
        return Vec::new();
    };
    select_values(option)
        .into_iter()
        .map(|(value, name)| ReasoningOption {
            is_default: value == *select.current_value.0,
            id: value,
            label: name,
        })
        .collect()
}

/// `agy usage` lines: model group, window, remaining percent and reset time,
/// separated by tabs. A reset at the Unix epoch means the window is unused.
fn parse_usage(output: &str) -> Vec<AgentUsageWindow> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').map(str::trim);
            let (group, window, remaining) = (fields.next()?, fields.next()?, fields.next()?);
            let remaining: f64 = remaining.strip_suffix('%')?.trim().parse().ok()?;
            let resets_at = fields
                .next()
                .and_then(|reset| chrono::DateTime::parse_from_rfc3339(reset).ok())
                .map(|reset| reset.with_timezone(&chrono::Utc))
                .filter(|reset| reset.timestamp() > 0);
            let window = window.strip_suffix(" Remaining").unwrap_or(window);
            Some(AgentUsageWindow {
                label: format!("{group} · {window}"),
                used_percent: (100.0 - remaining).clamp(0.0, 100.0),
                reset_description: None,
                resets_at,
            })
        })
        .collect()
}

/// Custom agents as `agy agents` lists them: a name, then its description
/// (`  %-15s %s`), under an optional heading that ends with a colon.
fn parse_agents(output: &str) -> Vec<AgentInfo> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.ends_with(':'))
        .map(|line| {
            let (name, description) = match line.split_once(char::is_whitespace) {
                Some((name, description)) => (name, Some(description.trim())),
                None => (line, None),
            };
            AgentInfo {
                id: name.to_owned(),
                label: name.to_owned(),
                description: description.filter(|d| !d.is_empty()).map(str::to_owned),
                is_default: false,
            }
        })
        .collect()
}

#[async_trait]
impl StandardCodingAgentExecutor for Antigravity {
    fn apply_overrides(&mut self, config: &ExecutorConfig) {
        if let Some(model) = &config.model_id {
            // A thought level belongs to the model it was chosen for.
            if self.model.as_ref() != Some(model) {
                self.reasoning = None;
            }
            self.model = Some(model.clone());
        }
        if let Some(reasoning) = &config.reasoning_id {
            self.reasoning = Some(reasoning.clone());
        }
        if let Some(agent) = &config.agent_id {
            self.agent = Some(agent.clone());
        }
        if let Some(policy) = &config.permission_policy {
            self.auto_approve =
                matches!(policy, PermissionPolicy::Auto | PermissionPolicy::DontAsk);
            self.dont_ask = matches!(policy, PermissionPolicy::DontAsk);
            self.plan = matches!(policy, PermissionPolicy::Plan);
        }
    }

    fn use_approvals(&mut self, approvals: Arc<dyn ExecutorApprovalService>) {
        self.approvals = Some(approvals);
    }

    /// A fresh session that answers once under refused tool requests. It sees
    /// the changes in the instructions, not the conversation.
    async fn generate_commit_message(
        &self,
        current_dir: &Path,
        _session_id: &str,
        instructions: &str,
        env: &ExecutionEnv,
    ) -> Result<Option<String>, ExecutorError> {
        let command = self.checked_command().await?;
        let model = acp::oneshot::ModelSelection::Native {
            agent: AGENT,
            model: self.model.clone(),
            reasoning: self.reasoning.clone(),
            // Not the user's `agentMode`: default mode asks before edits and
            // commands, and the one-shot refuses every request.
            mode: Some(DEFAULT_MODE.into()),
        };
        acp::oneshot::generate_text(command, current_dir, env, &self.cmd, model, instructions)
            .await
            .map(Some)
    }

    async fn spawn(
        &self,
        cwd: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.run(cwd, prompt, None, env).await
    }

    /// A rewind needs nothing more: the session id is the one of the turn it
    /// returns to, and the follow-up forks it.
    async fn spawn_follow_up(
        &self,
        cwd: &Path,
        prompt: &str,
        session_id: &str,
        _reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.run(cwd, prompt, Some(session_id), env).await
    }

    fn normalize_logs(&self, store: Arc<MsgStore>, cwd: &Path) -> Vec<tokio::task::JoinHandle<()>> {
        acp::normalize_logs(store, cwd)
    }

    fn default_mcp_config_path(&self) -> Option<PathBuf> {
        dirs::home_dir().map(|home| home.join(".gemini").join("config").join("mcp_config.json"))
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        utils::agent_availability("agy", &self.cmd)
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        let mut config = ExecutorConfig::new(BaseCodingAgent::Antigravity);
        config.model_id = self.model.clone();
        config.reasoning_id = self.reasoning.clone();
        config.agent_id = self.agent.clone();
        // Without an approval service (dont_ask) every request is approved.
        config.permission_policy = Some(match (self.plan, self.dont_ask, self.auto_approve) {
            (true, _, _) => PermissionPolicy::Plan,
            (false, true, _) => PermissionPolicy::DontAsk,
            (false, false, true) => PermissionPolicy::Auto,
            (false, false, false) => PermissionPolicy::Supervised,
        });
        config
    }

    async fn discover_options(
        &self,
        workdir: Option<&Path>,
        repo_path: Option<&Path>,
    ) -> Result<futures::stream::BoxStream<'static, json_patch::Patch>, ExecutorError> {
        use crate::executors::utils::{ProbeSlot, acquire_discovery_probe, executor_options_cache};
        let cwd = utils::discovery_dir(workdir, repo_path);
        let key = self.discovery_key(&cwd);
        let agent = self.clone();
        Ok(Box::pin(futures::stream::once(async move {
            let probe = match acquire_discovery_probe(&key).await {
                ProbeSlot::Cached(cached) => {
                    return patch::executor_discovered_options(cached.as_ref().clone());
                }
                ProbeSlot::Probe(probe) => probe,
            };
            let options = agent.discovered_options(cwd).await;
            if options.error.is_none() {
                executor_options_cache().put(key, options.clone());
            }
            drop(probe);
            patch::executor_discovered_options(options)
        })))
    }
}

impl Antigravity {
    /// The account's quota windows, as `agy usage` reports them.
    pub async fn read_account_usage(&self) -> Result<Vec<AgentUsageWindow>, ExecutorError> {
        let (program, _) = self.checked_command().await?.into_resolved().await?;
        let mut command = tokio::process::Command::new(program);
        command
            .arg("usage")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ExecutionEnv::new(Default::default(), false, String::new())
            .with_profile(&self.cmd)
            .apply_to_command(&mut command);
        let output = tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .map_err(|_| utils::agent_error("agy usage timed out."))?
            .map_err(ExecutorError::Io)?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if text.to_ascii_lowercase().contains("sign in") {
            return Err(ExecutorError::AuthRequired(LOGIN.into()));
        }
        if !output.status.success() {
            return Err(utils::agent_error(format!(
                "agy usage failed ({}).",
                output.status
            )));
        }
        Ok(parse_usage(&text))
    }

    /// Commands include the directory's project skills, so the catalog is
    /// cached per directory and command line.
    fn discovery_key(&self, cwd: &Path) -> crate::executor_discovery::ExecutorConfigCacheKey {
        crate::executor_discovery::ExecutorConfigCacheKey::new(
            Some(&cwd.to_path_buf()),
            format!(
                "{}|{}",
                serde_json::to_string(&self.cmd).unwrap_or_default(),
                self.agent.as_deref().unwrap_or_default()
            ),
            BaseCodingAgent::Antigravity,
        )
    }

    /// The thought level discovery found as the model's default. A forked
    /// session keeps its parent's level, so "Default" is sent explicitly.
    /// ponytail: before the first discovery it is unknown and the parent's
    /// level stays.
    fn default_thought_level(&self) -> Option<String> {
        let key = self.discovery_key(&utils::discovery_dir(None, None));
        let options = utils::executor_options_cache().get_stale(&key)?;
        let selector = &options.model_selector;
        let model = self.model.as_ref().or(selector.default_model.as_ref())?;
        selector
            .models
            .iter()
            .find(|candidate| &candidate.id == model)?
            .reasoning_options
            .iter()
            .find(|level| level.is_default)
            .map(|level| level.id.clone())
    }

    /// The selector catalog for `cwd`, with any discovery error in `error`.
    async fn discovered_options(&self, cwd: PathBuf) -> ExecutorDiscoveredOptions {
        let mut options = ExecutorDiscoveredOptions::default();
        options.model_selector.permissions = vec![
            PermissionPolicy::Supervised,
            PermissionPolicy::Auto,
            PermissionPolicy::DontAsk,
        ];
        match self.discover(cwd.clone()).await {
            Ok(discovered) => {
                if discovered.plan {
                    options
                        .model_selector
                        .permissions
                        .push(PermissionPolicy::Plan);
                }
                options.slash_commands = super::pi::slash_commands(discovered.commands);
                options.model_selector.default_model = discovered.default_model;
                options.model_selector.models = discovered.models;
            }
            Err(err) => options.error = Some(err.to_string()),
        }
        if let Ok(parts) = self.checked_command().await
            && let Ok((program, _)) = parts.into_resolved().await
        {
            let mut command = tokio::process::Command::new(program);
            command.arg("agents").current_dir(&cwd);
            ExecutionEnv::new(Default::default(), false, String::new())
                .with_profile(&self.cmd)
                .apply_to_command(&mut command);
            if let Ok(Ok(output)) = tokio::time::timeout(
                Duration::from_secs(10),
                utils::run_for_text(command, "", "agy agents"),
            )
            .await
            {
                options.model_selector.agents = parse_agents(&output);
            }
        }
        options
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selectors(value: serde_json::Value) -> SessionSelectors {
        let response: proto::NewSessionResponse = serde_json::from_value(value).unwrap();
        SessionSelectors::from_parts(response.modes, response.models, response.config_options)
    }

    #[test]
    fn reads_models_thought_levels_and_plan_from_config_options() {
        let selectors = selectors(serde_json::json!({
            "sessionId": "s",
            "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select",
                 "currentValue": "m-pro", "options": [
                    {"value": "m-pro", "name": "Model Pro"},
                    {"value": "m-flash", "name": "Model Flash"}]},
                {"id": "effort", "name": "Thinking", "category": "thought_level", "type": "select",
                 "currentValue": "high", "options": [
                    {"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
                {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                 "currentValue": "default", "options": [
                    {"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}]}
            ]
        }));
        let discovered = Discovered::read(&selectors);
        assert_eq!(discovered.default_model.as_deref(), Some("m-pro"));
        assert_eq!(
            discovered
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.name.as_str()))
                .collect::<Vec<_>>(),
            [("m-pro", "Model Pro"), ("m-flash", "Model Flash")]
        );
        assert!(discovered.plan);
        let levels = thought_levels(&selectors);
        assert_eq!(
            levels
                .iter()
                .map(|level| (level.id.as_str(), level.is_default))
                .collect::<Vec<_>>(),
            [("low", false), ("high", true)]
        );
    }

    #[test]
    fn falls_back_to_the_model_state_and_session_modes() {
        let selectors = selectors(serde_json::json!({
            "sessionId": "s",
            "models": {"currentModelId": "a", "availableModels": [
                {"modelId": "a", "name": "A"}, {"modelId": "b", "name": "B"}]},
            "modes": {"currentModeId": "default", "availableModes": [
                {"id": "default", "name": "Default"}]}
        }));
        let discovered = Discovered::read(&selectors);
        assert_eq!(discovered.models.len(), 2);
        assert_eq!(discovered.default_model.as_deref(), Some("a"));
        assert!(!discovered.plan);
    }

    #[test]
    fn policies_map_to_approval_flags_and_plan_mode() {
        let mut agy: Antigravity = serde_json::from_value(serde_json::json!({})).unwrap();
        let mut config = ExecutorConfig::new(BaseCodingAgent::Antigravity);
        for (policy, auto, dont_ask, plan) in [
            (PermissionPolicy::Auto, true, false, false),
            (PermissionPolicy::DontAsk, true, true, false),
            (PermissionPolicy::Supervised, false, false, false),
            (PermissionPolicy::Plan, false, false, true),
        ] {
            config.permission_policy = Some(policy.clone());
            agy.apply_overrides(&config);
            assert_eq!(
                (agy.auto_approve, agy.dont_ask, agy.plan),
                (auto, dont_ask, plan)
            );
            assert_eq!(agy.get_preset_options().permission_policy, Some(policy));
        }
        // A raw profile that drops the approval service approves everything.
        let raw: Antigravity =
            serde_json::from_value(serde_json::json!({"dont_ask": true})).unwrap();
        assert_eq!(
            raw.get_preset_options().permission_policy,
            Some(PermissionPolicy::DontAsk)
        );
    }

    /// A thought level saved for one model is not sent with another, which
    /// may have none.
    #[test]
    fn a_new_model_drops_the_previous_thought_level() {
        let mut agy: Antigravity = serde_json::from_value(
            serde_json::json!({"model": "gemini-4-carbon", "reasoning": "high"}),
        )
        .unwrap();
        let mut config = ExecutorConfig::new(BaseCodingAgent::Antigravity);
        config.model_id = Some("gemini-4-carbon".into());
        agy.apply_overrides(&config);
        assert_eq!(agy.reasoning.as_deref(), Some("high"));
        config.model_id = Some("gemini-pro-orchestrator".into());
        agy.apply_overrides(&config);
        assert_eq!(agy.reasoning, None);
        config.reasoning_id = Some("low".into());
        agy.apply_overrides(&config);
        assert_eq!(agy.reasoning.as_deref(), Some("low"));
    }

    #[test]
    fn default_reasoning_is_the_discovered_default_of_the_model() {
        let mut options = ExecutorDiscoveredOptions::default();
        options.model_selector.default_model = Some("m-default".into());
        let level = |id: &str, is_default| ReasoningOption {
            id: id.into(),
            label: id.into(),
            is_default,
        };
        let model = |id: &str, levels| ModelInfo {
            id: id.into(),
            name: id.into(),
            provider_id: None,
            reasoning_options: levels,
            service_tiers: Vec::new(),
        };
        options.model_selector.models = vec![
            model("m-default", vec![level("low", false), level("high", true)]),
            model("m-other", vec![level("low", true), level("high", false)]),
        ];
        // A command line no other test uses keeps this cache entry its own.
        let mut agy: Antigravity = serde_json::from_value(
            serde_json::json!({"additional_params": ["--default-level-test"]}),
        )
        .unwrap();
        utils::executor_options_cache().put(
            agy.discovery_key(&utils::discovery_dir(None, None)),
            options,
        );
        assert_eq!(agy.default_thought_level().as_deref(), Some("high"));
        agy.model = Some("m-other".into());
        assert_eq!(agy.default_thought_level().as_deref(), Some("low"));
    }

    #[test]
    fn reads_quota_windows_from_agy_usage() {
        let windows = parse_usage(
            "Gemini Models\tWeekly Limit Remaining\t98%\t2026-12-14T04:47:43Z\n\
             Claude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n\
             not a usage line\n",
        );
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label, "Gemini Models · Weekly Limit");
        assert_eq!(windows[0].used_percent, 2.0);
        assert_eq!(
            windows[0].resets_at.map(|reset| reset.to_rfc3339()),
            Some("2026-12-14T04:47:43+00:00".into())
        );
        assert_eq!(windows[1].used_percent, 0.0);
        assert_eq!(windows[1].resets_at, None);
    }

    #[test]
    fn parses_agent_names() {
        let agents =
            parse_agents("Available agents:\n  reviewer        Reviews code changes\n  docs\n\n");
        assert_eq!(
            agents
                .iter()
                .map(|agent| (agent.id.as_str(), agent.description.as_deref()))
                .collect::<Vec<_>>(),
            [("reviewer", Some("Reviews code changes")), ("docs", None)]
        );
    }
}
