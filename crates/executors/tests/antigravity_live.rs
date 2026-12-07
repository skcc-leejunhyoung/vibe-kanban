//! Opt-in checks against a real, signed-in Antigravity CLI (`agy`). They send
//! a few short prompts to the account's models. Run with
//! `VK_TEST_ANTIGRAVITY=1 cargo test -p executors --test antigravity_live -- --ignored --test-threads=1`.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use executors::{
    approvals::{ExecutorApprovalError, ExecutorApprovalService},
    env::ExecutionEnv,
    executors::{CodingAgent, ExecutorExitResult, StandardCodingAgentExecutor, acp::AcpEvent},
    logs::{NormalizedEntry, utils::patch::extract_normalized_entry_from_patch},
    model_selector::PermissionPolicy,
    profile::ExecutorConfig,
};
use futures::StreamExt;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;
use workspace_utils::{
    approvals::{ApprovalStatus, QuestionStatus},
    log_msg::LogMsg,
    msg_store::MsgStore,
};

/// Approves every tool request and remembers what was asked.
#[derive(Default)]
struct Approve(Mutex<Vec<String>>);

#[async_trait]
impl ExecutorApprovalService for Approve {
    async fn create_tool_approval(&self, tool: &str) -> Result<String, ExecutorApprovalError> {
        self.0.lock().unwrap().push(tool.to_owned());
        Ok(format!("approval-{tool}"))
    }
    async fn create_question_approval(
        &self,
        _: &str,
        _: usize,
    ) -> Result<String, ExecutorApprovalError> {
        Ok("question".into())
    }
    async fn wait_tool_approval(
        &self,
        _: &str,
        _: CancellationToken,
    ) -> Result<ApprovalStatus, ExecutorApprovalError> {
        Ok(ApprovalStatus::Approved)
    }
    async fn wait_question_answer(
        &self,
        _: &str,
        _: CancellationToken,
    ) -> Result<QuestionStatus, ExecutorApprovalError> {
        Ok(QuestionStatus::TimedOut)
    }
}

fn live() -> bool {
    std::env::var("VK_TEST_ANTIGRAVITY").is_ok_and(|value| value == "1")
}

fn antigravity(config: ExecutorConfig, approvals: Arc<Approve>) -> CodingAgent {
    let mut agent: CodingAgent = serde_json::from_value(json!({"ANTIGRAVITY": {}})).unwrap();
    agent.apply_overrides(&config);
    agent.use_approvals(approvals);
    agent
}

fn config(policy: PermissionPolicy) -> ExecutorConfig {
    let mut config = ExecutorConfig::new(executors::executors::BaseCodingAgent::Antigravity);
    config.model_id = Some("gemini-4-carbon".into());
    config.reasoning_id = Some("low".into());
    config.permission_policy = Some(policy);
    config
}

struct Turn {
    session: String,
    text: String,
    events: Vec<AcpEvent>,
    /// The conversation as Vibe Kanban shows it.
    entries: Vec<NormalizedEntry>,
    succeeded: bool,
}

async fn turn(agent: &CodingAgent, cwd: &Path, session: Option<&str>, prompt: &str) -> Turn {
    turn_with(agent, cwd, session, prompt, false).await
}

/// Runs a turn; `stop` interrupts it at the first streamed text.
async fn turn_with(
    agent: &CodingAgent,
    cwd: &Path,
    session: Option<&str>,
    prompt: &str,
    stop: bool,
) -> Turn {
    let env = ExecutionEnv::new(Default::default(), false, String::new());
    let mut spawned = match session {
        Some(id) => agent.spawn_follow_up(cwd, prompt, id, None, &env).await,
        None => agent.spawn(cwd, prompt, &env).await,
    }
    .expect("agy acp should start");
    let stdout = spawned.child.inner().stdout.take().unwrap();
    let exit = spawned.exit_signal.take().unwrap();
    let cancel = spawned.cancel.clone().filter(|_| stop);
    let store = Arc::new(MsgStore::new());
    let normalizers = agent.normalize_logs(store.clone(), cwd);
    let lines_store = store.clone();
    let reader = tokio::spawn(async move {
        let mut events = Vec::new();
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            lines_store.push_stdout(format!("{line}\n"));
            if let Ok(event) = serde_json::from_str::<AcpEvent>(&line) {
                if matches!(event, AcpEvent::Message(_))
                    && let Some(cancel) = &cancel
                {
                    cancel.cancel();
                }
                events.push(event);
            }
        }
        events
    });
    let status = tokio::time::timeout(Duration::from_secs(300), exit)
        .await
        .expect("turn should finish")
        .unwrap();
    let _ = spawned.child.kill().await;
    let events = tokio::time::timeout(Duration::from_secs(5), reader)
        .await
        .unwrap()
        .unwrap();
    store.push_finished();
    for task in normalizers {
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }
    let mut entries = std::collections::BTreeMap::new();
    for log in store.get_history() {
        if let LogMsg::JsonPatch(patch) = log
            && let Some((index, entry)) = extract_normalized_entry_from_patch(&patch)
        {
            entries.insert(index, entry);
        }
    }
    let entries = entries.into_values().collect();
    let mut text = String::new();
    let mut session = String::new();
    for event in &events {
        match event {
            AcpEvent::Message(agent_client_protocol::ContentBlock::Text(chunk)) => {
                text.push_str(&chunk.text)
            }
            AcpEvent::SessionStart(id) => session = id.clone(),
            _ => {}
        }
    }
    Turn {
        session,
        text,
        events,
        entries,
        succeeded: matches!(status, ExecutorExitResult::Success),
    }
}

fn errors(turn: &Turn) -> Vec<&String> {
    turn.events
        .iter()
        .filter_map(|event| match event {
            AcpEvent::Error(message) => Some(message),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn discovers_models_levels_plan_and_commands() {
    if !live() {
        return;
    }
    let agent = antigravity(config(PermissionPolicy::Supervised), Arc::default());
    let dir = tempfile::tempdir().unwrap();
    let mut stream = agent
        .discover_options(Some(dir.path()), None)
        .await
        .unwrap();
    let patch = stream.next().await.unwrap();
    let value = serde_json::to_value(&patch).unwrap();
    let options = &value[0]["value"];
    eprintln!("{}", serde_json::to_string_pretty(options).unwrap());
    assert!(options["error"].is_null(), "{options}");
    let models = options["model_selector"]["models"].as_array().unwrap();
    assert!(models.len() > 1);
    // Thought levels are read per model; orchestrator models have none.
    let levels = |id: &str| {
        models
            .iter()
            .find(|model| model["id"] == id)
            .map(|model| model["reasoning_options"].as_array().unwrap().len())
    };
    assert_eq!(levels("gemini-4-carbon"), Some(3));
    assert_eq!(levels("gemini-pro-orchestrator"), Some(0));
    let permissions = options["model_selector"]["permissions"].as_array().unwrap();
    assert!(permissions.contains(&json!("PLAN")));
    let commands: Vec<&str> = options["slash_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(commands.contains(&"compact"), "{commands:?}");
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn follow_ups_fork_so_a_rewind_drops_later_turns() {
    if !live() {
        return;
    }
    let agent = antigravity(config(PermissionPolicy::Supervised), Arc::default());
    let dir = tempfile::tempdir().unwrap();
    let first = turn(
        &agent,
        dir.path(),
        None,
        "Reply with exactly the word ALPHA.",
    )
    .await;
    assert!(first.succeeded, "{:?}", errors(&first));
    assert!(first.text.contains("ALPHA"), "{}", first.text);
    assert!(
        first.events.iter().any(|event| matches!(event,
            AcpEvent::TokenUsage(usage) if usage.total_tokens > 0 && usage.model_context_window > 0)),
        "the context gauge needs usage with a window"
    );
    let second = turn(
        &agent,
        dir.path(),
        Some(&first.session),
        "Remember the code word ZEBRA. Reply with exactly OK.",
    )
    .await;
    assert!(second.succeeded, "{:?}", errors(&second));
    assert_ne!(second.session, first.session, "a follow-up runs in a fork");
    let ask = "If you were told a code word in this conversation, reply with exactly that word; otherwise reply with exactly NONE.";
    let rewound = turn(&agent, dir.path(), Some(&first.session), ask).await;
    assert!(rewound.succeeded, "{:?}", errors(&rewound));
    // The dropped turn's word is gone (the model may call ALPHA a code word).
    assert!(!rewound.text.contains("ZEBRA"), "{}", rewound.text);
    let kept = turn(&agent, dir.path(), Some(&second.session), ask).await;
    assert!(kept.text.contains("ZEBRA"), "{}", kept.text);
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn supervised_asks_before_writing_and_auto_does_not() {
    if !live() {
        return;
    }
    let approvals = Arc::new(Approve::default());
    let agent = antigravity(config(PermissionPolicy::Supervised), approvals.clone());
    let dir = tempfile::tempdir().unwrap();
    let done = turn(
        &agent,
        dir.path(),
        None,
        "Create a file named hello.txt containing exactly: hi",
    )
    .await;
    assert!(done.succeeded, "{:?}", errors(&done));
    eprintln!("asked: {:?}", approvals.0.lock().unwrap());
    assert!(!approvals.0.lock().unwrap().is_empty(), "Supervised asks");
    assert!(dir.path().join("hello.txt").exists());

    let approvals = Arc::new(Approve::default());
    let agent = antigravity(config(PermissionPolicy::Auto), approvals.clone());
    let done = turn(
        &agent,
        dir.path(),
        None,
        "Create a file named auto.txt containing exactly: hi",
    )
    .await;
    assert!(done.succeeded, "{:?}", errors(&done));
    assert!(approvals.0.lock().unwrap().is_empty(), "Auto does not ask");
    assert!(dir.path().join("auto.txt").exists());
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn plan_mode_runs_and_commit_messages_are_generated() {
    if !live() {
        return;
    }
    let approvals = Arc::new(Approve::default());
    let agent = antigravity(config(PermissionPolicy::Plan), approvals);
    let dir = tempfile::tempdir().unwrap();
    let planned = turn(
        &agent,
        dir.path(),
        None,
        "Outline in two short steps how you would add a README to this folder. Do not create files.",
    )
    .await;
    assert!(planned.succeeded, "{:?}", errors(&planned));
    assert!(!planned.text.is_empty());
    let message = agent
        .generate_commit_message(
            dir.path(),
            &planned.session,
            "Write a one-line conventional commit message for adding README.md with a project title. Reply with only the message.",
            &ExecutionEnv::new(Default::default(), false, String::new()),
        )
        .await
        .unwrap()
        .unwrap();
    eprintln!("commit message: {message}");
    assert!(!message.trim().is_empty());
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn reads_a_chat_attachment_by_its_path() {
    if !live() {
        return;
    }
    let approvals = Arc::new(Approve::default());
    let agent = antigravity(config(PermissionPolicy::Auto), approvals);
    let dir = tempfile::tempdir().unwrap();
    let attachments = dir.path().join(".vibe-attachments");
    std::fs::create_dir(&attachments).unwrap();
    // A valid 16x16 solid red PNG: agy refuses a corrupt image, and the model
    // could then guess the colour from the bytes.
    let png = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=",
    )
    .unwrap();
    std::fs::write(attachments.join("swatch.png"), png).unwrap();
    let answer = turn(
        &agent,
        dir.path(),
        None,
        "![swatch](.vibe-attachments/swatch.png)\nWhat single color fills this image? Reply with one lowercase word.",
    )
    .await;
    // agy opened the image with its own file tool.
    assert!(
        answer.events.iter().any(|event| matches!(event,
            AcpEvent::ToolUpdate(update)
                if update.fields.status == Some(agent_client_protocol::ToolCallStatus::Completed)
                    && update.fields.title.as_deref().is_some_and(|title| title.contains("swatch.png")))),
        "{:?}",
        answer.events
    );
    assert!(answer.succeeded, "{:?}", errors(&answer));
    eprintln!("answer: {}", answer.text);
    assert!(
        answer.text.to_lowercase().contains("red"),
        "{}",
        answer.text
    );
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn edits_and_commands_render_as_file_changes_and_commands() {
    if !live() {
        return;
    }
    let agent = antigravity(config(PermissionPolicy::Auto), Arc::default());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "one\n").unwrap();
    let done = turn(
        &agent,
        dir.path(),
        None,
        "Change the line in notes.md from one to two by editing the file, then run the shell command `ls -1` and tell me its output.",
    )
    .await;
    assert!(done.succeeded, "{:?}", errors(&done));
    for entry in &done.entries {
        eprintln!(
            "{}",
            serde_json::to_string(&entry.entry_type)
                .unwrap()
                .chars()
                .take(400)
                .collect::<String>()
        );
    }
    let kinds: Vec<String> = done
        .entries
        .iter()
        .filter_map(|entry| {
            let value = serde_json::to_value(&entry.entry_type).ok()?;
            Some(value["action_type"]["action"].as_str()?.to_owned())
        })
        .collect();
    assert!(kinds.iter().any(|kind| kind == "file_edit"), "{kinds:?}");
    assert!(kinds.iter().any(|kind| kind == "command_run"), "{kinds:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.md"))
            .unwrap()
            .trim(),
        "two"
    );
}

#[tokio::test]
#[ignore = "sends prompts to a signed-in Antigravity CLI"]
async fn stop_interrupts_and_compact_runs_from_the_prompt() {
    if !live() {
        return;
    }
    let agent = antigravity(config(PermissionPolicy::Auto), Arc::default());
    let dir = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let stopped = turn_with(
        &agent,
        dir.path(),
        None,
        "Write the numbers from 1 to 400 as words, one per line.",
        true,
    )
    .await;
    eprintln!(
        "stopped after {:?}: {} chars",
        started.elapsed(),
        stopped.text.len()
    );
    assert!(stopped.succeeded, "{:?}", errors(&stopped));
    assert!(
        !stopped.text.contains("four hundred"),
        "the turn ran to the end"
    );
    let compacted = turn(&agent, dir.path(), Some(&stopped.session), "/compact").await;
    assert!(compacted.succeeded, "{:?}", errors(&compacted));
    let usage: Vec<(u32, u32)> = compacted
        .events
        .iter()
        .filter_map(|event| match event {
            AcpEvent::TokenUsage(usage) => Some((usage.total_tokens, usage.model_context_window)),
            _ => None,
        })
        .collect();
    eprintln!(
        "usage around /compact: {usage:?}; reply: {}",
        compacted.text
    );
}
