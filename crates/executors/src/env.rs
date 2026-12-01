use std::{collections::HashMap, path::PathBuf};

use git::GitService;
use tokio::process::Command;

use crate::command::CmdOverrides;

/// Repository context for executor operations
#[derive(Debug, Clone, Default)]
pub struct RepoContext {
    pub workspace_root: PathBuf,
    /// Names of repositories in the workspace (subdirectory names)
    pub repo_names: Vec<String>,
}

impl RepoContext {
    pub fn new(workspace_root: PathBuf, repo_names: Vec<String>) -> Self {
        Self {
            workspace_root,
            repo_names,
        }
    }

    pub fn repo_paths(&self) -> Vec<PathBuf> {
        self.repo_names
            .iter()
            .map(|name| self.workspace_root.join(name))
            .collect()
    }

    /// Check all repos for uncommitted changes.
    /// Returns a formatted string describing any uncommitted changes found,
    /// or an empty string if all repos are clean.
    pub async fn check_uncommitted_changes(&self) -> String {
        let repo_paths = self.repo_paths();
        if repo_paths.is_empty() {
            return String::new();
        }

        tokio::task::spawn_blocking(move || {
            let git = GitService::new();
            let mut all_status = String::new();

            for repo_path in &repo_paths {
                // Skip if not a git repository
                if !repo_path.join(".git").exists() {
                    continue;
                }

                match git.get_worktree_status(repo_path) {
                    Ok(status) if !status.entries.is_empty() => {
                        let mut status_output = String::new();
                        for entry in &status.entries {
                            status_output.push(entry.staged);
                            status_output.push(entry.unstaged);
                            status_output.push(' ');
                            status_output.push_str(&String::from_utf8_lossy(&entry.path));
                            status_output.push('\n');
                        }
                        all_status.push_str(&format!(
                            "\n{}:\n{}",
                            repo_path.display(),
                            status_output
                        ));
                    }
                    _ => {}
                }
            }

            all_status
        })
        .await
        .unwrap_or_default()
    }
}

/// The uncommitted-changes reminder a turn sends once after it ends normally.
#[derive(Debug, Clone)]
pub struct CommitReminder {
    pub repo: RepoContext,
    pub prompt: String,
}

impl CommitReminder {
    pub fn from_env(env: &ExecutionEnv) -> Option<Self> {
        env.commit_reminder.then(|| Self {
            repo: env.repo_context.clone(),
            prompt: env.commit_reminder_prompt.clone(),
        })
    }

    /// The reminder to send now, or `None` when nothing is left uncommitted.
    pub async fn prompt(&self) -> Option<String> {
        let status = self.repo.check_uncommitted_changes().await;
        (!status.is_empty()).then(|| format!("{}\n{}", self.prompt, status))
    }
}

/// Persists a model selection on the execution that received the settings command.
#[async_trait::async_trait]
pub trait SessionModelStore: std::fmt::Debug + Send + Sync {
    async fn save(&self, model: Option<&str>, tier: Option<&str>) -> std::io::Result<()>;
}

/// Environment variables to inject into executor processes
#[derive(Debug, Clone)]
pub struct ExecutionEnv {
    pub vars: HashMap<String, String>,
    pub session_model_store: Option<std::sync::Arc<dyn SessionModelStore>>,
    pub repo_context: RepoContext,
    pub commit_reminder: bool,
    pub commit_reminder_prompt: String,
    /// Session-wide rules for executors with a system channel. Only executors
    /// that apply them receive them; everyone else gets them in the prompt.
    pub system_instructions: Option<String>,
    /// Verified, repository-scoped paths for this OpenCode v2 execution only.
    pub opencode_memory_skills: Vec<PathBuf>,
}

impl ExecutionEnv {
    pub fn new(
        repo_context: RepoContext,
        commit_reminder: bool,
        commit_reminder_prompt: String,
    ) -> Self {
        Self {
            vars: HashMap::new(),
            session_model_store: None,
            repo_context,
            commit_reminder,
            commit_reminder_prompt,
            system_instructions: None,
            opencode_memory_skills: Vec::new(),
        }
    }

    /// The executor's own instructions followed by the session-wide ones.
    pub fn with_system_instructions(&self, own: Option<&str>) -> Option<String> {
        match (&self.system_instructions, own) {
            (Some(extra), Some(own)) if !own.trim().is_empty() => Some(format!("{own}\n\n{extra}")),
            (Some(extra), _) => Some(extra.clone()),
            (None, own) => own.map(str::to_string),
        }
    }

    /// Insert an environment variable
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.vars.insert(key.into(), value.into());
    }

    /// Merge additional vars into this env, preserving the runtime scratch path.
    pub fn merge(&mut self, other: &HashMap<String, String>) {
        self.vars.extend(
            other
                .iter()
                .filter(|(key, _)| {
                    !key.eq_ignore_ascii_case(workspace_utils::path::SCRATCH_DIR_ENV)
                })
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }

    /// Return a new env with overrides applied, except the protected scratch path.
    pub fn with_overrides(mut self, overrides: &HashMap<String, String>) -> Self {
        self.merge(overrides);
        self
    }

    /// Return a new env with profile env from CmdOverrides merged in.
    pub fn with_profile(self, cmd: &CmdOverrides) -> Self {
        if let Some(ref profile_env) = cmd.env {
            self.with_overrides(profile_env)
        } else {
            self
        }
    }

    /// Apply all environment variables to a Command
    pub fn apply_to_command(&self, command: &mut Command) {
        // A failed scratch setup must not leave a value inherited from the server.
        command.env_remove(workspace_utils::path::SCRATCH_DIR_ENV);
        for (key, value) in &self.vars {
            command.env(key, value);
        }
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.vars.contains_key(key)
    }

    pub fn get(&self, key: &str) -> Option<&String> {
        self.vars.get(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_overrides_runtime_env() {
        let mut base = ExecutionEnv::new(RepoContext::default(), false, String::new());
        base.insert("VK_PROJECT_NAME", "runtime");
        base.insert("FOO", "runtime");

        let mut profile = HashMap::new();
        profile.insert("FOO".to_string(), "profile".to_string());
        profile.insert("BAR".to_string(), "profile".to_string());

        let merged = base.with_overrides(&profile);

        assert_eq!(merged.vars.get("VK_PROJECT_NAME").unwrap(), "runtime");
        assert_eq!(merged.vars.get("FOO").unwrap(), "profile"); // overrides
        assert_eq!(merged.vars.get("BAR").unwrap(), "profile");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scratch_path_cannot_be_overridden_or_inherited() {
        let key = workspace_utils::path::SCRATCH_DIR_ENV;
        let overrides = CmdOverrides {
            env: Some(HashMap::from([(key.to_owned(), "unsafe".to_owned())])),
            ..Default::default()
        };
        for safe in [None, Some("verified")] {
            let mut env = ExecutionEnv::new(RepoContext::default(), false, String::new());
            if let Some(safe) = safe {
                env.insert(key, safe);
            }
            let env = env.with_profile(&overrides);
            let mut command = Command::new("/usr/bin/env");
            command.env(key, "inherited");
            env.apply_to_command(&mut command);
            let output = command.output().await.unwrap();
            assert!(output.status.success());
            let value = String::from_utf8(output.stdout).unwrap();
            let actual = value
                .lines()
                .find_map(|line| line.strip_prefix("VK_SCRATCH_DIR="));
            assert_eq!(actual, safe);
        }
    }

    fn git_repo(root: &std::path::Path, name: &str, dirty: bool) {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success()
        );
        if dirty {
            std::fs::write(dir.join("left-over.txt"), name).unwrap();
        }
    }

    /// The reminder covers every repository of the workspace and is empty
    /// only when all of them are clean.
    #[tokio::test]
    async fn reminder_lists_each_repository_with_changes() {
        let root = tempfile::tempdir().unwrap();
        for (name, dirty) in [("first", true), ("second", false), ("third", true)] {
            git_repo(root.path(), name, dirty);
        }
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        let all = CommitReminder {
            repo: RepoContext::new(
                root.path().to_path_buf(),
                names(&["first", "second", "third"]),
            ),
            prompt: "Commit.".into(),
        };
        let text = all.prompt().await.unwrap();
        assert!(text.starts_with("Commit.\n"));
        assert!(text.contains("/first") && text.contains("/third") && !text.contains("/second"));
        let clean = CommitReminder {
            repo: RepoContext::new(root.path().to_path_buf(), names(&["second"])),
            prompt: "Commit.".into(),
        };
        assert_eq!(clean.prompt().await, None);
        let off = ExecutionEnv::new(RepoContext::default(), false, String::new());
        assert!(CommitReminder::from_env(&off).is_none());
    }
}
