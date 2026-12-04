//! Prompt hooks: right before an agent turn spawns, the host asks the
//! automation worker what to add to the prompt. The worker runs its enabled
//! `prompt_hook` rules (user scripts) against the turn's context — workspace,
//! session, executor, repos, linked issue with its tags and project — and
//! returns text to put before and after the prompt. Scripts may also act
//! through the worker's actions (host API calls and the like).
//!
//! Applied at spawn time only, like the artifact rules: the stored user
//! prompt stays as written. A missing, slow or failing worker never blocks a
//! turn — the prompt then goes out unchanged.

use std::{sync::OnceLock, time::Duration};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The whole round trip, scripts included. A turn waits this long at most.
const HOOK_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptHookRequest {
    /// This host's id, as the worker's host bridges know it.
    pub host_id: String,
    /// `initial`, `follow_up` or `review`.
    pub kind: &'static str,
    pub prompt: String,
    /// Base executor, e.g. `CLAUDE_CODE`, `CODEX`.
    pub executor: Option<String>,
    pub variant: Option<String>,
    pub execution_id: Uuid,
    pub run_reason: String,
    pub workspace: PromptHookWorkspace,
    pub session: PromptHookSession,
    pub repos: Vec<PromptHookRepo>,
    /// The `vibe` run of the workspace, when one exists yet.
    pub vibe: Option<PromptHookVibe>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptHookWorkspace {
    pub id: Uuid,
    pub name: Option<String>,
    pub branch: String,
    pub in_place: bool,
    /// The linked cloud issue; the worker resolves its project and tags.
    pub issue_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptHookSession {
    pub id: Uuid,
    pub name: Option<String>,
    pub executor: Option<String>,
    pub ephemeral: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptHookRepo {
    pub id: Uuid,
    pub name: String,
    pub path: String,
    pub target_branch: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptHookVibe {
    pub phase: String,
    pub review_session_id: Option<Uuid>,
}

#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
pub struct PromptHookResult {
    #[serde(default)]
    pub prepend: String,
    #[serde(default)]
    pub append: String,
}

impl PromptHookResult {
    pub fn is_empty(&self) -> bool {
        self.prepend.trim().is_empty() && self.append.trim().is_empty()
    }

    /// `prepend`, the prompt and `append`, blank-line separated.
    pub fn apply(&self, prompt: &str) -> String {
        [self.prepend.trim(), prompt, self.append.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// This machine's host id (spawns `ioreg` on macOS, so computed once).
pub fn host_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(super::machine_id::generate_user_id)
}

/// Ask the worker. `None` when no worker is configured, it fails, or nothing
/// is to be added.
pub async fn ask(request: &PromptHookRequest) -> Option<PromptHookResult> {
    let (url, token) = super::automation::endpoint()?;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .build()
            .unwrap_or_default()
    });
    let response = client
        .post(format!("{}/api/hooks/prompt", url.trim_end_matches('/')))
        .bearer_auth(token)
        .timeout(HOOK_TIMEOUT)
        .json(request)
        .send()
        .await
        .inspect_err(|e| tracing::debug!("prompt hooks unavailable: {e}"))
        .ok()?;
    if !response.status().is_success() {
        tracing::warn!("prompt hooks answered {}", response.status());
        return None;
    }
    let result: PromptHookResult = response
        .json()
        .await
        .inspect_err(|e| tracing::warn!("prompt hooks answer unreadable: {e}"))
        .ok()?;
    (!result.is_empty()).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_wraps_the_prompt_and_skips_empty_parts() {
        let result = PromptHookResult {
            prepend: " before \n".into(),
            append: "after".into(),
        };
        assert_eq!(result.apply("prompt"), "before\n\nprompt\n\nafter");
        let only_append = PromptHookResult {
            prepend: "  ".into(),
            append: "after".into(),
        };
        assert_eq!(only_append.apply("prompt"), "prompt\n\nafter");
        assert!(PromptHookResult::default().is_empty());
        assert!(!only_append.is_empty());
    }

    #[test]
    fn missing_fields_read_as_empty() {
        let result: PromptHookResult = serde_json::from_str(r#"{"append":"x"}"#).unwrap();
        assert_eq!(result.prepend, "");
        assert_eq!(result.append, "x");
    }
}
