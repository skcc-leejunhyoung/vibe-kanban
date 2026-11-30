use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use enum_dispatch::enum_dispatch;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{
    actions::{
        coding_agent_follow_up::CodingAgentFollowUpRequest,
        coding_agent_initial::CodingAgentInitialRequest, review::ReviewRequest,
        script::ScriptRequest,
    },
    approvals::ExecutorApprovalService,
    env::ExecutionEnv,
    executors::{
        BaseCodingAgent, CodingAgent, ExecutorError, SpawnedChild,
        utils::{SlashCommandCall, parse_slash_command},
    },
    profile::{ExecutorConfig, ExecutorConfigs},
};
pub mod coding_agent_follow_up;
pub mod coding_agent_initial;
pub mod review;
pub mod script;

pub use review::RepoReviewContext;

#[enum_dispatch]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[serde(tag = "type")]
pub enum ExecutorActionType {
    CodingAgentInitialRequest,
    CodingAgentFollowUpRequest,
    ScriptRequest,
    ReviewRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ExecutorAction {
    pub typ: ExecutorActionType,
    pub next_action: Option<Box<ExecutorAction>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub automation_origin: Option<AutomationOrigin>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutomationOrigin {
    pub routine_id: String,
    pub routine_chain: Vec<String>,
}

impl ExecutorAction {
    pub fn new(typ: ExecutorActionType, next_action: Option<Box<ExecutorAction>>) -> Self {
        Self {
            typ,
            next_action,
            automation_origin: None,
        }
    }

    pub fn with_automation_origin(mut self, origin: Option<AutomationOrigin>) -> Self {
        self.automation_origin = origin.clone();
        if let Some(next) = self.next_action {
            self.next_action = Some(Box::new(next.with_automation_origin(origin)));
        }
        self
    }
    pub fn append_action(mut self, action: ExecutorAction) -> Self {
        if let Some(next) = self.next_action {
            self.next_action = Some(Box::new(next.append_action(action)));
        } else {
            self.next_action = Some(Box::new(action));
        }
        self
    }

    pub fn typ(&self) -> &ExecutorActionType {
        &self.typ
    }

    pub fn next_action(&self) -> Option<&ExecutorAction> {
        self.next_action.as_deref()
    }

    pub fn base_executor(&self) -> Option<BaseCodingAgent> {
        match self.typ() {
            ExecutorActionType::CodingAgentInitialRequest(request) => Some(request.base_executor()),
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                Some(request.base_executor())
            }
            ExecutorActionType::ReviewRequest(request) => Some(request.base_executor()),
            ExecutorActionType::ScriptRequest(_) => None,
        }
    }

    pub fn executor_config(&self) -> Option<&ExecutorConfig> {
        match self.typ() {
            ExecutorActionType::CodingAgentInitialRequest(request) => {
                Some(&request.executor_config)
            }
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                Some(&request.executor_config)
            }
            ExecutorActionType::ReviewRequest(request) => Some(&request.executor_config),
            ExecutorActionType::ScriptRequest(_) => None,
        }
    }

    pub fn effective_dir(&self, current_dir: &Path) -> std::path::PathBuf {
        match self.typ() {
            ExecutorActionType::CodingAgentInitialRequest(request) => {
                request.effective_dir(current_dir)
            }
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                request.effective_dir(current_dir)
            }
            ExecutorActionType::ReviewRequest(request) => request.effective_dir(current_dir),
            ExecutorActionType::ScriptRequest(_) => current_dir.to_path_buf(),
        }
    }
}

#[async_trait]
#[enum_dispatch(ExecutorActionType)]
pub trait Executable {
    async fn spawn(
        &self,
        current_dir: &Path,
        approvals: Arc<dyn ExecutorApprovalService>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError>;
}

#[async_trait]
impl Executable for ExecutorAction {
    async fn spawn(
        &self,
        current_dir: &Path,
        approvals: Arc<dyn ExecutorApprovalService>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        // Keep transport instructions out of the persisted user prompt. Apply
        // them to initial, resumed and review requests through the same path.
        let mut action = self.typ.clone();
        let mut env = env.clone();
        apply_artifact_instructions(&mut action, &mut env);
        action.spawn(current_dir, approvals, &env).await
    }
}

/// Claude appends these to its system prompt and Codex sends them as developer
/// instructions, so each session holds one copy that survives compaction. The
/// prompt then carries only a one-line reminder: without it Sonnet ignored the
/// system copy in every trial (Opus and Codex followed it either way). Other
/// executors receive the full rules at the end of every prompt.
fn apply_artifact_instructions(action: &mut ExecutorActionType, env: &mut ExecutionEnv) {
    let (config, review) = match action {
        ExecutorActionType::CodingAgentInitialRequest(request) => (&request.executor_config, false),
        ExecutorActionType::CodingAgentFollowUpRequest(request) => {
            (&request.executor_config, false)
        }
        ExecutorActionType::ReviewRequest(request) => (&request.executor_config, true),
        ExecutorActionType::ScriptRequest(_) => return,
    };
    let agent = ExecutorConfigs::get_cached().get_coding_agent(&config.profile_id());
    // The `vk` lines only when the server actually put `vk` on PATH.
    let cli = workspace_utils::agent_cli::vk_binary_dir().is_some();
    let instructions = with_cli(ARTIFACT_INSTRUCTIONS, CLI_INSTRUCTIONS, cli);
    let suffix = if has_system_channel(agent.as_ref(), review) {
        // Native commands still get the rules, so a compaction reinjects them.
        env.system_instructions = Some(instructions);
        with_cli(ARTIFACT_REMINDER, CLI_REMINDER, cli)
    } else {
        instructions
    };
    let prompt = match action {
        ExecutorActionType::CodingAgentInitialRequest(request) => &mut request.prompt,
        ExecutorActionType::CodingAgentFollowUpRequest(request) => &mut request.prompt,
        ExecutorActionType::ReviewRequest(request) => &mut request.prompt,
        ExecutorActionType::ScriptRequest(_) => return,
    };
    append_artifact_instructions(prompt, &suffix);
}

fn with_cli(rules: &str, cli_rules: &str, cli: bool) -> String {
    if cli {
        format!("{rules}{cli_rules}")
    } else {
        rules.to_string()
    }
}

/// Codex reviews drop developer instructions. `ccr code` re-joins Claude's
/// argv into a `sh -c` line where the rules' backticks break the command.
fn has_system_channel(agent: Option<&CodingAgent>, review: bool) -> bool {
    match agent {
        Some(CodingAgent::ClaudeCode(claude)) => !claude.claude_code_router.unwrap_or(false),
        Some(CodingAgent::Codex(_)) => !review,
        _ => false,
    }
}

fn append_artifact_instructions(prompt: &mut String, suffix: &str) {
    // Native slash commands must keep their exact arguments (for example /fast off).
    if parse_slash_command::<SlashCommandCall<'_>>(prompt).is_some() {
        return;
    }
    prompt.push_str("\n\n");
    prompt.push_str(suffix);
}

// Both constants also carry the live-summary rules: the status block rides the
// same channel as the artifact rules, so one copy survives compaction.
const ARTIFACT_REMINDER: &str = "[Artifacts] Attach each deliverable on its own line as \
     [Title](relative/path \"vibe-artifact\"). The full artifact rules are in your instructions. \
     [Status] Keep the ```vibe-status block current: plain prose under 1000 visible characters \
     telling someone without context what this work is and how far it has come; the full \
     rules are in your instructions. [Scratch] If $VK_SCRATCH_DIR is set, use it for files you must not commit; otherwise keep them outside the repository.";

const CLI_REMINDER: &str = " [CLI] The `vk` command on PATH reads and controls Vibe Kanban \
     (workspaces, sessions, issues, git, events); run `vk --help`.";

const ARTIFACT_INSTRUCTIONS: &str = "[Artifacts]\n\
             Only attach deliverables you intentionally want the user to preview or download. \
             On its own line, use [Title](relative/path \"vibe-artifact\"). \
             Paths are relative to your working directory or absolute, and must remain inside the workspace; \
             wrap a path that contains spaces in angle brackets: [Title](<my file.png> \"vibe-artifact\"). \
             For inline HTML, SVG or Mermaid, add vibe-artifact after the code fence language \
             (for example: ```mermaid vibe-artifact). \
             Vibe renders attached HTML directly in an interactive, sandboxed chat preview, \
             including its CSS and JavaScript. Attached images, GIFs, videos (mp4, webm), \
             PDF and Office documents (docx, xlsx, pptx) also render as inline previews, \
             up to 90 MiB per file. The preview appears in place of the attachment line, \
             so attach each deliverable in the message where you present it, as soon as it is complete. \
             Prefer one artifact per assistant turn; do not attach the same artifact again in commentary and the final reply. \
             When asked to create or render HTML, SVG or Mermaid, \
             attach that deliverable as the primary result. Screenshots can help verify your work; \
             use them as the deliverable when the user requests an image. \
             Save the final HTML inside the workspace, or attach a complete inline HTML document. \
             Prefer self-contained HTML; preview blocks external network requests and cannot run server code. \
             Keep interactive HTML compact, ideally within one chat viewport. Registered input artifacts grow \
             to fit their content without an internal page scrollbar, path header or collapse control. \
             Avoid viewport-based heights (such as 100vh), fixed tall layouts and nested scrolling panels; \
             use short steps, tabs or pagination for longer forms and dashboards. \
             For non-sensitive user input, use an HTML form with data-vibe-form and internal submit/cancel \
             controls (data-vibe-cancel), attach it, then register its schema with `vk session artifacts request --help`. \
             Only registered forms accept input in the chat. Use delivery=wait and read `vk session artifacts result` \
             while this execution waits, or delivery=follow_up for the same session's next turn. Never request secrets. \
             Ordinary file reads, edits, build outputs, links and unmarked code blocks are not attachments. \
             Do not attach source citations or intermediate files unless requested. \
             When delegating deliverables, pass this attachment convention to the subagent.\n\
             \n\
             [Status]\n\
             Keep a live summary of this workspace for someone who has not seen the task. \
             Write it as a fenced code block whose opening line is exactly ```vibe-status and whose \
             closing line is exactly ```, written in one piece in a single message, in the user's \
             language. It is plain prose: one paragraph, or two when the reader must act on something \
             such as a question. The first sentence says what this work is and how far it has come; \
             then the request or symptom, what you verified (with numbers), what remains, and any \
             decision you need from the user. No labels, bullet points, headings, file names or \
             function names. Stay under 1000 visible characters; markdown links such as \
             [text](relative/path \"vibe-artifact\") are allowed and their markup is not counted: \
             to link a deliverable, attach it on its own line in your reply as usual and reuse that \
             path in the block. Rewrite the whole block whenever the situation changes: when you \
             start a turn, after a meaningful result, and before you finish. The app stores the \
             block as the workspace summary and shows a small marker in its place; write your \
             normal reply around it rather than repeating its text in prose. Skip the block only \
             when the entire reply must be machine-readable, such as a JSON-only answer; a required \
             final line such as VIBE_RESULT: still follows the block.\n\
             \n\
             [Scratch]\n\
             Files you need but must not commit (evidence, logs, intermediate data, one-off \
             scripts) go in $VK_SCRATCH_DIR when it is set; otherwise keep them outside the repository. \
             Attach a scratch file by its absolute path.";

const CLI_INSTRUCTIONS: &str = "\n\n[CLI]\n\
             The `vk` command on PATH gives you Vibe Kanban itself: workspaces, sessions and \
             their logs, issues, git and pull requests, events and notifications, on this host \
             or a paired one (`--host`). Start with `vk --help`; every command takes `--json`. \
             Writes are gated by the user's agent-access settings and a denied call explains why.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

    #[test]
    fn artifact_instructions_preserve_native_commands_and_explain_explicit_attachments() {
        for command in ["/fast off", "/compact", "/custom argument"] {
            let mut prompt = command.to_string();
            append_artifact_instructions(&mut prompt, ARTIFACT_INSTRUCTIONS);
            assert_eq!(prompt, command);
        }
        let mut prompt = "Create a report".to_string();
        append_artifact_instructions(&mut prompt, ARTIFACT_INSTRUCTIONS);
        assert!(prompt.starts_with("Create a report\n\n[Artifacts]"));
        assert!(prompt.contains("[Title](relative/path \"vibe-artifact\")"));
        assert!(prompt.contains("```mermaid vibe-artifact"));
        assert!(prompt.contains("create or render HTML, SVG or Mermaid"));
        assert!(prompt.contains("Prefer one artifact per assistant turn"));
        assert!(
            prompt.contains("without an internal page scrollbar, path header or collapse control")
        );
        assert!(prompt.contains("Avoid viewport-based heights (such as 100vh)"));
        // The live-summary rules ride along in both the full text and the reminder.
        assert!(prompt.contains("\n\n[Status]\n"));
        assert!(prompt.contains("```vibe-status"));
        assert!(prompt.contains("under 1000 visible characters"));
        assert!(ARTIFACT_REMINDER.contains("[Status] Keep the ```vibe-status block current"));
        let reminder = with_cli(ARTIFACT_REMINDER, CLI_REMINDER, true);
        assert!(reminder.contains("use it for files you must not commit"));
        let instructions = with_cli(ARTIFACT_INSTRUCTIONS, CLI_INSTRUCTIONS, true);
        assert!(instructions.contains("follows the block.\n\n[Scratch]\nFiles you need"));
        assert!(instructions.contains("by its absolute path.\n\n[CLI]\nThe `vk` command"));
        assert!(!with_cli(ARTIFACT_INSTRUCTIONS, CLI_INSTRUCTIONS, false).contains("[CLI]"));
    }

    #[test]
    fn artifact_instructions_use_the_system_channel_where_one_survives() {
        use crate::{
            actions::coding_agent_follow_up::CodingAgentFollowUpRequest, profile::ExecutorConfig,
        };
        let initial = |executor| {
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: "Create a report".into(),
                executor_config: ExecutorConfig::new(executor),
                working_dir: None,
                handoff_from: None,
                handoff_session_id: None,
                handoff_user_prompt: None,
            })
        };
        let review = |executor| {
            ExecutorActionType::ReviewRequest(ReviewRequest {
                executor_config: ExecutorConfig::new(executor),
                context: None,
                prompt: "Review".into(),
                session_id: None,
                discard_from_message_id: None,
                working_dir: None,
            })
        };
        let prompt = |action: &ExecutorActionType| match action {
            ExecutorActionType::CodingAgentInitialRequest(r) => r.prompt.clone(),
            ExecutorActionType::CodingAgentFollowUpRequest(r) => r.prompt.clone(),
            ExecutorActionType::ReviewRequest(r) => r.prompt.clone(),
            ExecutorActionType::ScriptRequest(_) => String::new(),
        };
        let apply = |mut action: ExecutorActionType| {
            let mut env = ExecutionEnv::new(Default::default(), false, String::new());
            apply_artifact_instructions(&mut action, &mut env);
            (prompt(&action), env.system_instructions)
        };
        let follow_up = ExecutorActionType::CodingAgentFollowUpRequest(
            serde_json::from_value::<CodingAgentFollowUpRequest>(serde_json::json!({
                "prompt": "/compact",
                "session_id": "s",
                "executor_config": { "executor": "CODEX" },
            }))
            .unwrap(),
        );
        for action in [
            initial(BaseCodingAgent::ClaudeCode),
            initial(BaseCodingAgent::Codex),
            review(BaseCodingAgent::ClaudeCode),
        ] {
            let before = prompt(&action);
            let (after, system) = apply(action);
            assert_eq!(after, format!("{before}\n\n{ARTIFACT_REMINDER}"));
            assert_eq!(system.as_deref(), Some(ARTIFACT_INSTRUCTIONS));
        }
        // Native commands keep their exact text but still carry the rules, so
        // a compaction reinjects them.
        let (after, system) = apply(follow_up);
        assert_eq!(after, "/compact");
        assert_eq!(system.as_deref(), Some(ARTIFACT_INSTRUCTIONS));
        for action in [
            initial(BaseCodingAgent::Gemini),
            review(BaseCodingAgent::Codex),
        ] {
            let (after, system) = apply(action);
            assert!(after.ends_with(ARTIFACT_INSTRUCTIONS));
            assert_eq!(system, None);
        }
    }

    #[test]
    fn routed_claude_keeps_the_rules_in_the_prompt() {
        let claude = |router: bool| {
            CodingAgent::ClaudeCode(
                serde_json::from_value(serde_json::json!({ "claude_code_router": router }))
                    .unwrap(),
            )
        };
        assert!(has_system_channel(Some(&claude(false)), true));
        assert!(!has_system_channel(Some(&claude(true)), false));
        assert!(!has_system_channel(None, false));
    }

    #[test]
    fn system_instructions_follow_the_executor_own() {
        let mut env = ExecutionEnv::new(Default::default(), false, String::new());
        assert_eq!(
            env.with_system_instructions(Some("own")).as_deref(),
            Some("own")
        );
        assert_eq!(env.with_system_instructions(None), None);
        env.system_instructions = Some("rules".into());
        assert_eq!(
            env.with_system_instructions(Some("own")).as_deref(),
            Some("own\n\nrules")
        );
        assert_eq!(
            env.with_system_instructions(Some(" ")).as_deref(),
            Some("rules")
        );
        assert_eq!(env.with_system_instructions(None).as_deref(), Some("rules"));
    }

    fn script_action(next_action: Option<Box<ExecutorAction>>) -> ExecutorAction {
        ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "true".to_string(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::SetupScript,
                working_dir: None,
            }),
            next_action,
        )
    }

    #[test]
    fn automation_origin_is_applied_to_the_full_action_chain() {
        let origin = AutomationOrigin {
            routine_id: "routine-child".to_string(),
            routine_chain: vec!["routine-parent".to_string(), "routine-child".to_string()],
        };
        let action = script_action(Some(Box::new(script_action(None))))
            .with_automation_origin(Some(origin.clone()));

        assert_eq!(action.automation_origin, Some(origin.clone()));
        assert_eq!(
            action
                .next_action()
                .and_then(|next| next.automation_origin.clone()),
            Some(origin)
        );
    }
}
