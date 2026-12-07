use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::anyhow;
use api_types::AgentMemoryKind;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use command_group::AsyncGroupChild;
use db::{
    DBService,
    models::{
        coding_agent_turn::CodingAgentTurn,
        execution_process::{
            ExecutionContext, ExecutionProcess, ExecutionProcessRunReason, ExecutionProcessStatus,
        },
        execution_process_logs::ExecutionProcessLogs,
        execution_process_repo_state::ExecutionProcessRepoState,
        merge::{Merge, MergeStatus},
        pending_rate_limit_resume::PendingRateLimitResume,
        repo::Repo,
        scratch::DraftFollowUpData,
        session::{CreateSession, Session},
        session_message_index::SessionMessageIndex,
        tag::Tag,
        vibe_run::{MergeWait, PrRequest, VibeRun},
        workspace::Workspace,
        workspace_repo::{RepoWithTargetBranch, WorkspaceRepo},
    },
};
use deployment::DeploymentError;
use executors::{
    actions::{
        Executable, ExecutorAction, ExecutorActionType,
        coding_agent_initial::CodingAgentInitialRequest,
    },
    approvals::{ExecutorApprovalService, NoopExecutorApprovalService},
    env::{ExecutionEnv, RepoContext, SessionModelStore},
    executors::{
        BaseCodingAgent, CancellationToken, ExecutorExitResult, ExecutorExitSignal,
        StandardCodingAgentExecutor, SubagentLiveHandle,
        opencode_v2::memory_skill_dirs,
        utils::{SlashCommandCall, parse_slash_command},
    },
    logs::{NormalizedEntryType, utils::patch::extract_normalized_entry_from_patch},
    profile::{ExecutorConfig, ExecutorConfigs},
};
use futures::{FutureExt, StreamExt, TryStreamExt, stream::select};
use git::{GitService, GitServiceError};
use services::services::{
    agent_journal,
    approvals::{Approvals, executor_approvals::ExecutorApprovalBridge},
    commit_message,
    config::{Config, DEFAULT_COMMIT_REMINDER_PROMPT},
    container::{
        ContainerError, ContainerLocks, ContainerRef, ContainerService, SessionStopSignals,
        VibeStep, coding_turn_request, lock_repo_checkout,
    },
    diff_stream::{self, DiffStreamHandle},
    events::EventService,
    file::FileService,
    notification::NotificationService,
    queued_message::{DrainHold, QueuedMessageService},
    remote_client::RemoteClient,
    remote_sync, session_message_indexer, vibe_orchestrator,
    vibe_orchestrator::{
        EVENT_CLEANUP_FAILED, EVENT_MERGE_RESULT, EVENT_TURN_ENDED, MergeOutcome, MergeWaitState,
        PromptKind, VibePhase, emit_event, next_merge_wait, parse_vibe_result,
    },
    vibe_tags,
};
use tokio::{
    sync::{Notify, RwLock},
    task::JoinHandle,
};
use tokio_util::io::ReaderStream;
use utils::{
    log_msg::LogMsg,
    msg_store::MsgStore,
    text::{Utf8Decoder, git_branch_id, short_uuid, truncate_to_char_boundary},
};
use uuid::Uuid;
use workspace_manager::{RepoWorkspaceInput, WorkspaceError, WorkspaceManager};

use crate::{command, copy};

const WORKSPACE_TOUCH_DEBOUNCE: Duration = Duration::from_mins(2);
const GIB: u64 = 1024 * 1024 * 1024;
const DEFAULT_EXTRA_CARGO_CACHE_MAX_GIB: u64 = 60;
const DEFAULT_MIN_FREE_DISK_GIB: u64 = 40;

impl LocalContainerService {
    /// Retry only queued automatic prompts; a failed lookup never started a turn.
    pub async fn retry_autopilot_queue(&self) -> anyhow::Result<()> {
        let pool = &self.db.pool;
        let Some(workspace) = Workspace::find_active_autopilot(pool).await? else {
            return Ok(());
        };
        for session in Session::find_by_workspace_id(pool, workspace.id).await? {
            if self
                .queued_message_service
                .ready_front(session.id)
                .is_some_and(|message| message.data.autopilot_policy)
                && let Err(error) = self.drain_queue_if_idle(&session, &workspace).await
            {
                tracing::warn!(session_id = %session.id, %error, "Autopilot queue retry failed");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct CargoCachePruneStats {
    removed_targets: usize,
    busy_targets: usize,
    removed_bytes: u64,
}

impl CargoCachePruneStats {
    fn merge(&mut self, other: Self) {
        self.removed_targets += other.removed_targets;
        self.busy_targets += other.busy_targets;
        self.removed_bytes = self.removed_bytes.saturating_add(other.removed_bytes);
    }
}

#[derive(Debug, Default)]
struct ExtraCargoCachePruneReport {
    configured_targets: usize,
    measured_targets: usize,
    total_bytes_before: u64,
    available_bytes_before: u64,
    pressure_triggered: bool,
    stats: CargoCachePruneStats,
}

#[derive(Debug, Default)]
struct DockerCachePruneReport {
    configured: bool,
    active_build: bool,
    succeeded: bool,
    summary: Option<String>,
}

/// A child's byte stream as log messages.
///
/// `ReaderStream` cuts on read boundaries, which land mid-character for
/// non-ASCII output. Decoding each chunk with `String::from_utf8_lossy` would
/// burn the straddling character into U+FFFD before anything downstream could
/// reassemble it, so carry the incomplete tail across chunks instead. A chunk
/// that is nothing but a held-back tail decodes to "" and is dropped rather
/// than pushed as an empty log message.
fn decoded_log_stream<R>(
    reader: R,
    wrap: fn(String) -> LogMsg,
) -> impl futures::Stream<Item = Result<LogMsg, io::Error>>
where
    R: tokio::io::AsyncRead,
{
    let mut decoder = Utf8Decoder::new();
    ReaderStream::new(reader)
        .map_ok(move |chunk| decoder.push(&chunk))
        .try_filter(|text| std::future::ready(!text.is_empty()))
        .map_ok(wrap)
}

fn path_size(path: &Path) -> io::Result<u64> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(0);
    }
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Ok(0);
    }

    let mut total = 0u64;
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() && !file_type.is_symlink() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                total = total.saturating_add(entry.metadata()?.len());
            }
        }
    }
    Ok(total)
}

fn cargo_debug_size(target_dir: &Path) -> io::Result<Option<u64>> {
    match std::fs::symlink_metadata(target_dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }

    let debug_dir = target_dir.join("debug");
    match std::fs::symlink_metadata(&debug_dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }

    match std::fs::symlink_metadata(debug_dir.join(".cargo-lock")) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }

    let mut bytes = 0u64;
    for entry in std::fs::read_dir(debug_dir)? {
        let entry = entry?;
        if entry.file_name() != ".cargo-lock" {
            bytes = bytes.saturating_add(path_size(&entry.path())?);
        }
    }
    Ok(Some(bytes))
}

fn prune_cargo_debug_dir(target_dir: &Path) -> io::Result<CargoCachePruneStats> {
    let debug_dir = target_dir.join("debug");
    let incremental_dir = debug_dir.join("incremental");
    for dir in [target_dir, &debug_dir, &incremental_dir] {
        match std::fs::symlink_metadata(dir) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return Ok(CargoCachePruneStats::default()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(CargoCachePruneStats::default());
            }
            Err(error) => return Err(error),
        }
    }

    let lock_path = debug_dir.join(".cargo-lock");
    match std::fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Ok(CargoCachePruneStats::default()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(CargoCachePruneStats::default());
        }
        Err(error) => return Err(error),
    };

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Ok(CargoCachePruneStats {
                busy_targets: 1,
                ..CargoCachePruneStats::default()
            });
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }

    // Keep dependencies, build-script outputs and fingerprints warm for rebuilds.
    let removed_bytes = path_size(&incremental_dir)?;
    match std::fs::remove_dir_all(&incremental_dir) {
        Ok(()) => Ok(CargoCachePruneStats {
            removed_targets: 1,
            removed_bytes,
            ..CargoCachePruneStats::default()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(CargoCachePruneStats::default())
        }
        Err(error) => Err(error),
    }
}

fn prune_stale_cargo_debug_caches(workspace_dir: &Path) -> io::Result<CargoCachePruneStats> {
    let mut pending = vec![workspace_dir.to_path_buf()];
    let mut stats = CargoCachePruneStats::default();
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_dir() || file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            match entry.file_name().to_str() {
                Some("target") => {
                    stats.merge(prune_cargo_debug_dir(&path)?);
                }
                Some(".git") | Some("node_modules") => {}
                _ => pending.push(path),
            }
        }
    }
    Ok(stats)
}

fn prune_extra_cargo_targets(
    target_dirs: Vec<PathBuf>,
    available_bytes: u64,
    max_total_bytes: u64,
    min_free_bytes: u64,
) -> io::Result<ExtraCargoCachePruneReport> {
    let mut report = ExtraCargoCachePruneReport {
        configured_targets: target_dirs.len(),
        available_bytes_before: available_bytes,
        ..ExtraCargoCachePruneReport::default()
    };
    let mut measured = Vec::new();
    for target_dir in target_dirs {
        if let Some(bytes) = cargo_debug_size(&target_dir)? {
            report.measured_targets += 1;
            report.total_bytes_before = report.total_bytes_before.saturating_add(bytes);
            measured.push((bytes, target_dir));
        }
    }

    let mut remaining_bytes = report.total_bytes_before;
    let mut estimated_available = available_bytes;
    report.pressure_triggered =
        remaining_bytes > max_total_bytes || estimated_available < min_free_bytes;
    if !report.pressure_triggered {
        return Ok(report);
    }

    measured.sort_unstable_by(|left, right| right.0.cmp(&left.0));
    for (_, target_dir) in measured {
        if remaining_bytes <= max_total_bytes && estimated_available >= min_free_bytes {
            break;
        }
        let stats = prune_cargo_debug_dir(&target_dir)?;
        remaining_bytes = remaining_bytes.saturating_sub(stats.removed_bytes);
        estimated_available = estimated_available.saturating_add(stats.removed_bytes);
        report.stats.merge(stats);
    }
    Ok(report)
}

fn checkout_cargo_target_dirs(current_dir: &Path, home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut target_dirs = Vec::new();
    if let Some(root) = current_dir.ancestors().find(|candidate| {
        candidate
            .join("crates/local-deployment/Cargo.toml")
            .is_file()
            && candidate.join("npx-cli").is_dir()
    }) {
        target_dirs.extend([
            root.join("target"),
            root.join("crates/remote/target"),
            root.join("crates/relay-tunnel/target"),
        ]);
    }
    if let Some(home_dir) = home_dir {
        target_dirs.push(home_dir.join(".cache/vk-agents-target"));
    }
    target_dirs
}

fn configured_extra_cargo_target_dirs() -> Vec<PathBuf> {
    let current_dir = std::env::current_dir().unwrap_or_default();
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let mut target_dirs = checkout_cargo_target_dirs(&current_dir, home_dir.as_deref());
    if let Some(cargo_target_dir) = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from) {
        target_dirs.push(cargo_target_dir);
    }
    if let Some(raw) = std::env::var_os("VIBE_KANBAN_EXTRA_CARGO_TARGET_DIRS") {
        target_dirs.extend(std::env::split_paths(&raw));
    }

    let mut seen = HashSet::new();
    target_dirs
        .into_iter()
        .filter(|path| {
            if !path.is_absolute() {
                tracing::warn!(path = %path.display(), "Ignoring relative Cargo cache target");
                return false;
            }
            seen.insert(path.clone())
        })
        .collect()
}

#[cfg(unix)]
fn docker_build_active() -> bool {
    std::process::Command::new("ps")
        .args(["-Ao", "command="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(is_docker_build_command)
        })
}

#[cfg(not(unix))]
fn docker_build_active() -> bool {
    false
}

fn is_docker_build_command(command: &str) -> bool {
    let tokens: Vec<_> = command.split_whitespace().collect();
    tokens.iter().enumerate().any(|(index, token)| {
        let executable = Path::new(token)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(token);
        let args = &tokens[index + 1..];
        match executable {
            "docker" | "docker-compose" => args.iter().any(|arg| matches!(*arg, "build" | "bake")),
            "buildctl" => args.contains(&"build"),
            _ => false,
        }
    })
}

fn final_output_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.chars().take(256).collect())
}

fn prune_docker_build_cache() -> DockerCachePruneReport {
    let Some(max_storage) =
        std::env::var_os("VIBE_KANBAN_DOCKER_CACHE_MAX_STORAGE").filter(|value| !value.is_empty())
    else {
        return DockerCachePruneReport::default();
    };
    if docker_build_active() {
        return DockerCachePruneReport {
            configured: true,
            active_build: true,
            ..DockerCachePruneReport::default()
        };
    }

    match std::process::Command::new("docker")
        .args(["buildx", "prune", "--force", "--max-used-space"])
        .arg(max_storage)
        .output()
    {
        Ok(output) => DockerCachePruneReport {
            configured: true,
            succeeded: output.status.success(),
            summary: final_output_line(if output.status.success() {
                &output.stdout
            } else {
                &output.stderr
            }),
            ..DockerCachePruneReport::default()
        },
        Err(error) => DockerCachePruneReport {
            configured: true,
            summary: Some(error.to_string()),
            ..DockerCachePruneReport::default()
        },
    }
}

fn gib_limit_from_env(name: &str, default_gib: u64) -> u64 {
    match std::env::var(name) {
        Ok(raw) => match raw.parse::<u64>().ok().and_then(|gib| gib.checked_mul(GIB)) {
            Some(bytes) => bytes,
            None => {
                tracing::warn!(name, value = raw, default_gib, "Ignoring invalid GiB limit");
                default_gib * GIB
            }
        },
        Err(_) => default_gib * GIB,
    }
}

#[cfg(unix)]
fn available_space(path: &Path) -> io::Result<u64> {
    let stats = nix::sys::statvfs::statvfs(path).map_err(io::Error::other)?;
    Ok(u64::from(stats.blocks_available()).saturating_mul(stats.fragment_size()))
}

#[cfg(not(unix))]
fn available_space(_path: &Path) -> io::Result<u64> {
    Ok(u64::MAX)
}

fn minimum_available_space(target_dirs: &[PathBuf]) -> u64 {
    // ponytail: configured targets normally share one local volume; use the
    // minimum observed free space until cross-volume cache policies are needed.
    target_dirs
        .iter()
        .filter(|path| path.exists())
        .filter_map(|path| available_space(path).ok())
        .min()
        .unwrap_or(u64::MAX)
}

/// Budget for the agent-image cache: content-addressed display copies of images
/// the agent viewed from outside a workspace. Nothing but chat rendering
/// references them and they no longer die with their worktree, so the cache
/// needs its own ceiling. An evicted image degrades its chat entry back to a
/// plain tool row.
const AGENT_IMAGE_CACHE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy)]
struct AgentImageCachePruneStats {
    removed_files: usize,
    removed_bytes: u64,
    retained_bytes: u64,
}

/// Drop the oldest cached agent images until the directory fits `budget_bytes`.
/// Only the `agent-` names the log normalizer writes are considered, so a file
/// that ended up here by other means is never deleted.
fn prune_agent_image_cache(dir: &Path, budget_bytes: u64) -> io::Result<AgentImageCachePruneStats> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        // Nothing cached yet is the common case, not a failure.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(AgentImageCachePruneStats::default());
        }
        Err(error) => return Err(error),
    };

    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("agent-"))
        {
            continue;
        }
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        total_bytes = total_bytes.saturating_add(metadata.len());
        files.push((
            metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
            metadata.len(),
            entry.path(),
        ));
    }

    let mut stats = AgentImageCachePruneStats {
        retained_bytes: total_bytes,
        ..AgentImageCachePruneStats::default()
    };
    if total_bytes <= budget_bytes {
        return Ok(stats);
    }

    // ponytail: content-hash names are written once and never rewritten, so
    // mtime orders by first sighting rather than last view. Good enough while
    // eviction is a rare ceiling; touch on serve if it starts evicting live
    // conversations.
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, len, path) in files {
        if stats.retained_bytes <= budget_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_err() {
            continue;
        }
        stats.removed_files += 1;
        stats.removed_bytes = stats.removed_bytes.saturating_add(len);
        stats.retained_bytes = stats.retained_bytes.saturating_sub(len);
    }
    Ok(stats)
}

// Safety net for draining the stdout/stderr forwarder: normally the pipes EOF
// promptly once the child (and its process group) exit, but an orphaned child
// that inherited the pipe (e.g. an MCP server) can hold it open. Since the
// orphan SIGKILL only runs after this drain, cap the wait so a stuck pipe can
// never deadlock session finalization (and every follow-up gated behind it).
const FORWARDER_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

// Cap on each remaining output stage of a finished process (pipeline setup,
// log normalizers, log storage) before the follow-up barrier opens. A stage
// past it is aborted and finalization carries on: one stuck consumer must not
// keep the session's follow-ups and queue waiting forever.
const OUTPUT_DRAIN_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(30)
};

/// Join an output task, aborting it once `deadline` passes. Abort only lands
/// at an await point; a task stuck in synchronous work keeps its worker, but
/// finalization stops waiting for it either way.
async fn join_or_abort(
    mut handle: JoinHandle<()>,
    deadline: tokio::time::Instant,
    exec_id: Uuid,
    task: &str,
) {
    if tokio::time::timeout_at(deadline, &mut handle)
        .await
        .is_err()
    {
        handle.abort();
        tracing::warn!(%exec_id, "{task} did not finish in time; finalizing without it");
    }
}

// Defensive upper bound on how long a follow-up will wait for the previous
// execution's session finalization to drain. The barrier normally opens within
// the drain window, but a narrow stop/exit-monitor interleaving could leave an
// execution registered without a matching ready. Cap the wait so a leaked
// registration degrades to a slightly stale follow-up instead of a permanent
// per-session hang.
const SESSION_READY_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

// How long a stop lets the executor wind the agent down itself (Claude:
// interrupt → final result → exit) before the process group is signalled.
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct SessionFinalizationBarrier {
    active: RwLock<HashMap<Uuid, HashSet<Uuid>>>,
    changed: Notify,
}

#[derive(Default)]
struct OutputPipelineBarrier {
    ready: RwLock<HashSet<Uuid>>,
    changed: Notify,
}

impl OutputPipelineBarrier {
    async fn mark_ready(&self, execution_id: Uuid) {
        self.ready.write().await.insert(execution_id);
        self.changed.notify_waiters();
    }

    async fn wait_until_ready(&self, execution_id: Uuid) {
        loop {
            let changed = self.changed.notified();
            if self.ready.read().await.contains(&execution_id) {
                return;
            }
            changed.await;
        }
    }

    async fn remove(&self, execution_id: Uuid) {
        self.ready.write().await.remove(&execution_id);
    }
}

impl SessionFinalizationBarrier {
    async fn mark_active(&self, session_id: Uuid, execution_id: Uuid) {
        self.active
            .write()
            .await
            .entry(session_id)
            .or_default()
            .insert(execution_id);
    }

    async fn mark_ready(&self, session_id: Uuid, execution_id: Uuid) {
        let mut active = self.active.write().await;
        if let Some(executions) = active.get_mut(&session_id) {
            executions.remove(&execution_id);
            if executions.is_empty() {
                active.remove(&session_id);
            }
        }
        drop(active);
        self.changed.notify_waiters();
    }

    async fn wait_until_ready(&self, session_id: Uuid) {
        loop {
            // Register before checking the map so a transition between the
            // check and await cannot be missed.
            let changed = self.changed.notified();
            if !self.active.read().await.contains_key(&session_id) {
                return;
            }
            changed.await;
        }
    }
}

#[derive(Clone)]
pub struct LocalContainerService {
    db: DBService,
    events: EventService,
    workspace_manager: WorkspaceManager,
    child_store: Arc<RwLock<HashMap<Uuid, Arc<RwLock<AsyncGroupChild>>>>>,
    cancellation_tokens: Arc<RwLock<HashMap<Uuid, CancellationToken>>>,
    /// Live per-process clients for individual subagent control; removed
    /// alongside the child handle so stops are rejected once the process died.
    subagent_handles: Arc<RwLock<HashMap<Uuid, SubagentLiveHandle>>>,
    msg_stores: Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>>,
    /// Tracks background tasks that stream logs to the database.
    /// When stopping execution, we await these to ensure logs are fully persisted.
    db_stream_handles: Arc<RwLock<HashMap<Uuid, JoinHandle<()>>>>,
    /// Tracks the fire-and-forget task forwarding child stdout/stderr into the
    /// MsgStore. Awaited at exit so post-completion log reads see all output.
    forwarder_handles: Arc<RwLock<HashMap<Uuid, JoinHandle<()>>>>,
    normalizer_handles: Arc<RwLock<HashMap<Uuid, Vec<JoinHandle<()>>>>>,
    exit_monitor_handles: Arc<RwLock<HashMap<Uuid, JoinHandle<()>>>>,
    output_pipeline: Arc<OutputPipelineBarrier>,
    session_finalization: Arc<SessionFinalizationBarrier>,
    deferred_finalizations: Arc<RwLock<HashMap<Uuid, DeferredFinalization>>>,
    workspace_touch_times: Arc<RwLock<HashMap<Uuid, Instant>>>,
    container_locks: ContainerLocks,
    session_start_locks: ContainerLocks,
    session_stop_signals: SessionStopSignals,
    config: Arc<RwLock<Config>>,
    git: GitService,
    file_service: FileService,
    approvals: Approvals,
    queued_message_service: QueuedMessageService,
    notification_service: NotificationService,
    remote_client: Option<RemoteClient>,
}

/// Pure plan describing how `handle_execution_post_completion` should wrap up a
/// finished execution, separated from the DB/IO side effects so the terminal-turn
/// branching can be unit-tested. See [`LocalContainerService::plan_post_completion`].
#[derive(Debug, PartialEq)]
struct PostCompletionPlan {
    /// Run the chained next action (e.g. cleanup script / next coding step).
    start_next: bool,
    /// Emit the "skipping cleanup script - no changes" log (no-changes turn).
    log_skip_cleanup: bool,
    /// `Some(has_chained_follow_up)` => finalize via `finalize_with_queued_followup`,
    /// draining any queued follow-up. `None` => leave finalization to a later
    /// execution in the chain.
    finalize_with_queue: Option<bool>,
}

#[derive(Clone, Copy)]
struct DeferredFinalization {
    execution_process_id: Uuid,
    has_chained_follow_up: bool,
    keep_queue: bool,
}

impl LocalContainerService {
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        db: DBService,
        events: EventService,
        workspace_manager: WorkspaceManager,
        msg_stores: Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>>,
        config: Arc<RwLock<Config>>,
        git: GitService,
        file_service: FileService,
        approvals: Approvals,
        queued_message_service: QueuedMessageService,
        remote_client: Option<RemoteClient>,
    ) -> Self {
        let child_store = Arc::new(RwLock::new(HashMap::new()));
        let cancellation_tokens = Arc::new(RwLock::new(HashMap::new()));
        let subagent_handles = Arc::new(RwLock::new(HashMap::new()));
        let db_stream_handles = Arc::new(RwLock::new(HashMap::new()));
        let forwarder_handles = Arc::new(RwLock::new(HashMap::new()));
        let normalizer_handles = Arc::new(RwLock::new(HashMap::new()));
        let exit_monitor_handles = Arc::new(RwLock::new(HashMap::new()));
        let output_pipeline = Arc::new(OutputPipelineBarrier::default());
        let session_finalization = Arc::new(SessionFinalizationBarrier::default());
        let workspace_touch_times = Arc::new(RwLock::new(HashMap::new()));
        let container_locks = Arc::new(RwLock::new(HashMap::new()));
        let session_start_locks = Arc::new(RwLock::new(HashMap::new()));
        let notification_service =
            NotificationService::new(config.clone(), db.pool.clone(), remote_client.clone());

        let container = LocalContainerService {
            db,
            events,
            workspace_manager,
            child_store,
            cancellation_tokens,
            subagent_handles,
            msg_stores,
            db_stream_handles,
            forwarder_handles,
            normalizer_handles,
            exit_monitor_handles,
            output_pipeline,
            session_finalization,
            deferred_finalizations: Default::default(),
            workspace_touch_times,
            container_locks,
            session_start_locks,
            session_stop_signals: Default::default(),
            config,
            git,
            file_service,
            approvals,
            queued_message_service,
            notification_service,
            remote_client,
        };

        container.spawn_workspace_cleanup();

        container
    }

    fn map_workspace_manager_error(err: WorkspaceError) -> ContainerError {
        match err {
            WorkspaceError::Database(err) => ContainerError::Sqlx(err),
            WorkspaceError::Worktree(err) => ContainerError::Worktree(err),
            WorkspaceError::GitService(err) => ContainerError::GitServiceError(err),
            WorkspaceError::Io(err) => ContainerError::Io(err),
            WorkspaceError::NoRepositories => {
                ContainerError::Other(anyhow!("No repositories provided"))
            }
            WorkspaceError::Repo(err) => ContainerError::Other(anyhow!(err)),
            WorkspaceError::WorkspaceNotFound => {
                ContainerError::Other(anyhow!("Workspace not found"))
            }
            WorkspaceError::RepoAlreadyAttached => {
                ContainerError::Other(anyhow!("Repository already attached to workspace"))
            }
            WorkspaceError::BranchNotFound { repo_name, branch } => ContainerError::Other(anyhow!(
                "Branch '{}' does not exist in repository '{}'",
                branch,
                repo_name
            )),
            WorkspaceError::PartialCreation(msg) => ContainerError::Other(anyhow!(msg)),
        }
    }

    async fn workspace_repo_inputs(
        &self,
        workspace_id: Uuid,
    ) -> Result<(Vec<Repo>, Vec<RepoWorkspaceInput>), ContainerError> {
        let workspace_repos =
            WorkspaceRepo::find_by_workspace_id(&self.db.pool, workspace_id).await?;
        if workspace_repos.is_empty() {
            return Err(ContainerError::Other(anyhow!(
                "Workspace has no repositories configured"
            )));
        }

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace_id).await?;
        let target_branches: HashMap<_, _> = workspace_repos
            .iter()
            .map(|wr| (wr.repo_id, wr.target_branch.clone()))
            .collect();

        let workspace_inputs: Vec<RepoWorkspaceInput> = repositories
            .iter()
            .map(|repo| {
                let target_branch = target_branches.get(&repo.id).cloned().ok_or_else(|| {
                    ContainerError::Other(anyhow!(
                        "Missing target branch mapping for repo {} in workspace {}",
                        repo.id,
                        workspace_id
                    ))
                })?;
                Ok(RepoWorkspaceInput::new(repo.clone(), target_branch))
            })
            .collect::<Result<_, ContainerError>>()?;

        Ok((repositories, workspace_inputs))
    }

    async fn get_child_from_store(&self, id: &Uuid) -> Option<Arc<RwLock<AsyncGroupChild>>> {
        let map = self.child_store.read().await;
        map.get(id).cloned()
    }

    async fn add_child_to_store(&self, id: Uuid, exec: AsyncGroupChild) {
        let mut map = self.child_store.write().await;
        map.insert(id, Arc::new(RwLock::new(exec)));
    }

    async fn remove_child_from_store(&self, id: &Uuid) {
        let mut map = self.child_store.write().await;
        map.remove(id);
    }

    async fn add_cancellation_token(&self, id: Uuid, token: CancellationToken) {
        let mut map = self.cancellation_tokens.write().await;
        map.insert(id, token);
    }

    async fn add_subagent_handle(&self, id: Uuid, handle: SubagentLiveHandle) {
        let mut map = self.subagent_handles.write().await;
        map.insert(id, handle);
    }

    async fn remove_subagent_handle(&self, id: &Uuid) {
        let mut map = self.subagent_handles.write().await;
        map.remove(id);
    }

    async fn take_cancellation_token(&self, id: &Uuid) -> Option<CancellationToken> {
        let mut map = self.cancellation_tokens.write().await;
        map.remove(id)
    }

    async fn add_db_stream_handle(&self, id: Uuid, handle: JoinHandle<()>) {
        let mut map = self.db_stream_handles.write().await;
        map.insert(id, handle);
    }

    async fn take_db_stream_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        let mut map = self.db_stream_handles.write().await;
        map.remove(id)
    }

    async fn add_forwarder_handle(&self, id: Uuid, handle: JoinHandle<()>) {
        let mut map = self.forwarder_handles.write().await;
        map.insert(id, handle);
    }

    async fn take_forwarder_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        let mut map = self.forwarder_handles.write().await;
        map.remove(id)
    }

    async fn take_exit_monitor_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        let mut map = self.exit_monitor_handles.write().await;
        map.remove(id)
    }

    /// A turn that left a repo with conflicted files or a rebase in progress is
    /// the conflict dialog with nobody to click it: publish it like one
    /// (`git.operation_failed`, op `agent_turn`) so an agent can act on it.
    fn publish_turn_conflicts(&self, ctx: &ExecutionContext, workspace_root: &std::path::Path) {
        let workspace = ctx.workspace.id.to_string();
        for repo in &ctx.repos {
            let worktree = workspace_root.join(&repo.name);
            let files = self.git.get_conflicted_files(&worktree).unwrap_or_default();
            let rebasing = self.git.is_rebase_in_progress(&worktree).unwrap_or(false);
            if files.is_empty() && !rebasing {
                continue;
            }
            let repo_id = repo.id.to_string();
            let target = utils::git_ops::Target {
                workspace: &workspace,
                repo: Some(&repo_id),
                retry_args: "",
            };
            let failure = utils::git_ops::agent_turn_conflicts(&target, files, rebasing);
            let mut data = serde_json::to_value(&failure).unwrap_or_default();
            if let Some(map) = data.as_object_mut() {
                map.insert("repo_id".into(), serde_json::json!(repo.id));
                map.insert("branch".into(), serde_json::json!(ctx.workspace.branch));
            }
            agent_journal::publish(
                "git.operation_failed",
                Some(ctx.workspace.id),
                Some(ctx.session.id),
                Some(ctx.execution_process.id),
                data,
            );
        }
    }

    /// Quarantine a workspace the automatic cleanup cannot safely evaluate.
    /// Returning `Ok` (rather than `Err`) is the point: the expiry query skips
    /// blocked workspaces, so this replaces a warning that repeated on every
    /// 30-minute pass with a single recorded reason the user can act on.
    async fn block_cleanup(
        &self,
        workspace: &Workspace,
        reason: &str,
    ) -> Result<(), ContainerError> {
        if Workspace::mark_cleanup_blocked(&self.db.pool, workspace.id, reason).await? {
            tracing::warn!(
                workspace_id = %workspace.id,
                reason,
                "Cannot verify uncommitted changes; excluding workspace from automatic cleanup. Delete it explicitly to reclaim the directory."
            );
        }
        Ok(())
    }

    async fn cleanup_workspace(
        &self,
        workspace: &Workspace,
        preserve_uncommitted: bool,
    ) -> Result<(), ContainerError> {
        // SAFETY: in-place ("quick chat") workspaces point `container_ref` at the
        // user's REAL checkout. Removing that directory or its branch here would
        // delete the user's repository, so cleanup is a strict no-op for them.
        // (They are also excluded from `find_expired_for_cleanup` up front.)
        if workspace.in_place {
            tracing::debug!(
                "Skipping cleanup for in-place workspace {} (real checkout at {:?})",
                workspace.id,
                workspace.container_ref
            );
            return Ok(());
        }

        let Some(container_ref) = &workspace.container_ref else {
            return Ok(());
        };
        let workspace_dir = PathBuf::from(container_ref);

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;

        if preserve_uncommitted {
            if repositories.is_empty() && workspace_dir.try_exists()? {
                return self
                    .block_cleanup(workspace, "repository metadata is missing")
                    .await;
            }
            for repo in &repositories {
                let path = workspace_dir.join(&repo.name);
                // A previous partial cleanup may already have removed this repo.
                if !path.try_exists()? {
                    continue;
                }
                // Git status includes both tracked changes and untracked files.
                // A failure here means the directory survived but is no longer a
                // usable worktree (pruned admin dir, moved main repo, partial
                // cleanup). We cannot tell whether work would be lost, so we
                // neither delete nor retry forever — we quarantine it.
                let status = match self.git().get_worktree_status(&path) {
                    Ok(status) => status,
                    Err(error) => {
                        return self
                            .block_cleanup(
                                workspace,
                                &format!("{} is not a readable git worktree: {error}", repo.name),
                            )
                            .await;
                    }
                };
                if !status.entries.is_empty() {
                    tracing::info!(workspace_id = %workspace.id, "Preserving workspace with uncommitted changes");
                    return Ok(());
                }
            }
        }

        if repositories.is_empty() {
            tracing::warn!(
                "No repositories found for workspace {}, cleaning up workspace directory only",
                workspace.id
            );
            if let Err(e) = tokio::fs::remove_dir_all(&workspace_dir).await
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        } else {
            WorkspaceManager::cleanup_workspace(&workspace_dir, &repositories)
                .await
                .map_err(Self::map_workspace_manager_error)?;
        }

        Workspace::mark_worktree_deleted(&self.db.pool, workspace.id).await?;
        Ok(())
    }

    async fn cleanup_expired_workspaces(&self) -> Result<(), DeploymentError> {
        if std::env::var("DISABLE_WORKTREE_CLEANUP").is_ok() {
            tracing::info!(
                "Expired workspace cleanup is disabled via DISABLE_WORKTREE_CLEANUP environment variable"
            );
            return Ok(());
        }

        let build_cache_summary = Workspace::build_cache_cleanup_summary(&self.db.pool).await?;
        let expired_workspaces = Workspace::find_expired_for_cleanup(&self.db.pool, None).await?;
        let mut worktree_cleanup_failures = 0usize;
        let mut worktree_recheck_skips = 0usize;
        if expired_workspaces.is_empty() {
            tracing::debug!("No expired workspaces found");
        } else {
            tracing::info!(
                "Found {} expired workspaces to clean up",
                expired_workspaces.len()
            );
            for workspace in &expired_workspaces {
                // Earlier deletions may take time. Recheck activity and archive/pin
                // state immediately before touching this workspace's filesystem.
                let Some(current) =
                    Workspace::find_expired_for_cleanup(&self.db.pool, Some(workspace.id))
                        .await?
                        .pop()
                else {
                    worktree_recheck_skips += 1;
                    continue;
                };
                if let Err(error) = self.cleanup_workspace(&current, true).await {
                    worktree_cleanup_failures += 1;
                    tracing::warn!(
                        workspace_id = %current.id,
                        %error,
                        "Workspace cleanup failed; will retry on the next cleanup pass"
                    );
                }
            }
        }

        let stale_build_caches =
            Workspace::find_expired_for_build_cache_cleanup(&self.db.pool, None).await?;
        let mut workspace_cache_stats = CargoCachePruneStats::default();
        for workspace in &stale_build_caches {
            let Some(current) =
                Workspace::find_expired_for_build_cache_cleanup(&self.db.pool, Some(workspace.id))
                    .await?
                    .pop()
            else {
                continue;
            };
            let workspace_id = current.id;
            let Some(workspace_dir) = current.container_ref.map(PathBuf::from) else {
                continue;
            };
            match tokio::task::spawn_blocking(move || {
                prune_stale_cargo_debug_caches(&workspace_dir)
            })
            .await
            {
                Ok(Ok(stats)) => {
                    if stats.removed_targets > 0 || stats.busy_targets > 0 {
                        tracing::info!(
                            %workspace_id,
                            cargo_cache_cleanup_scope = "incremental",
                            removed_debug_directories = stats.removed_targets,
                            busy_debug_directories = stats.busy_targets,
                            removed_bytes = stats.removed_bytes,
                            "Processed stale Cargo incremental outputs"
                        );
                    }
                    workspace_cache_stats.merge(stats);
                }
                Ok(Err(error)) => tracing::warn!(
                    %workspace_id,
                    %error,
                    "Failed to remove stale Cargo incremental outputs; will retry"
                ),
                Err(error) => tracing::warn!(
                    %workspace_id,
                    %error,
                    "Cargo debug cleanup task failed; will retry"
                ),
            }
        }

        let extra_target_dirs = configured_extra_cargo_target_dirs();
        let extra_target_count = extra_target_dirs.len();
        let available_bytes = minimum_available_space(&extra_target_dirs);
        let max_total_bytes = gib_limit_from_env(
            "VIBE_KANBAN_EXTRA_CARGO_CACHE_MAX_GIB",
            DEFAULT_EXTRA_CARGO_CACHE_MAX_GIB,
        );
        let min_free_bytes =
            gib_limit_from_env("VIBE_KANBAN_MIN_FREE_DISK_GIB", DEFAULT_MIN_FREE_DISK_GIB);
        let extra_report = if extra_target_dirs.is_empty() {
            ExtraCargoCachePruneReport::default()
        } else {
            match tokio::task::spawn_blocking(move || {
                prune_extra_cargo_targets(
                    extra_target_dirs,
                    available_bytes,
                    max_total_bytes,
                    min_free_bytes,
                )
            })
            .await
            {
                Ok(Ok(report)) => report,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "Failed to process configured Cargo caches; will retry");
                    ExtraCargoCachePruneReport {
                        configured_targets: extra_target_count,
                        ..ExtraCargoCachePruneReport::default()
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Configured Cargo cache cleanup task failed; will retry");
                    ExtraCargoCachePruneReport {
                        configured_targets: extra_target_count,
                        ..ExtraCargoCachePruneReport::default()
                    }
                }
            }
        };

        let docker_report = match tokio::task::spawn_blocking(prune_docker_build_cache).await {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(%error, "Docker build-cache cleanup task failed; will retry");
                DockerCachePruneReport::default()
            }
        };
        if docker_report.configured && !docker_report.active_build && !docker_report.succeeded {
            tracing::warn!(
                summary = ?docker_report.summary,
                "Docker build-cache cleanup failed; will retry"
            );
        }

        let agent_image_stats = match tokio::task::spawn_blocking(|| {
            prune_agent_image_cache(
                &utils::path::agent_image_cache_dir(),
                AGENT_IMAGE_CACHE_BUDGET_BYTES,
            )
        })
        .await
        {
            Ok(Ok(stats)) => stats,
            Ok(Err(error)) => {
                tracing::warn!(%error, "Agent image cache cleanup failed; will retry");
                AgentImageCachePruneStats::default()
            }
            Err(error) => {
                tracing::warn!(%error, "Agent image cache cleanup task failed; will retry");
                AgentImageCachePruneStats::default()
            }
        };

        tracing::info!(
            cargo_cache_cleanup_scope = "incremental",
            worktree_candidates = expired_workspaces.len(),
            worktree_recheck_skips,
            worktree_cleanup_failures,
            build_cache_total = build_cache_summary.total,
            build_cache_candidates = build_cache_summary.eligible,
            excluded_unmanaged = build_cache_summary.unmanaged,
            excluded_running = build_cache_summary.running,
            excluded_pinned = build_cache_summary.pinned,
            excluded_in_place = build_cache_summary.in_place,
            excluded_deleted = build_cache_summary.worktree_deleted,
            excluded_never_completed = build_cache_summary.never_completed,
            excluded_too_recent = build_cache_summary.too_recent,
            stale_cache_candidates = stale_build_caches.len(),
            extra_configured_targets = extra_report.configured_targets,
            extra_measured_targets = extra_report.measured_targets,
            extra_cache_bytes_before = extra_report.total_bytes_before,
            available_bytes_before = extra_report.available_bytes_before,
            extra_pressure_triggered = extra_report.pressure_triggered,
            docker_cache_configured = docker_report.configured,
            docker_build_active = docker_report.active_build,
            docker_cache_prune_succeeded = docker_report.succeeded,
            docker_cache_prune_summary = ?docker_report.summary,
            removed_debug_directories = workspace_cache_stats.removed_targets
                + extra_report.stats.removed_targets,
            busy_debug_directories = workspace_cache_stats.busy_targets
                + extra_report.stats.busy_targets,
            removed_bytes = workspace_cache_stats
                .removed_bytes
                .saturating_add(extra_report.stats.removed_bytes),
            agent_images_removed = agent_image_stats.removed_files,
            agent_image_bytes_removed = agent_image_stats.removed_bytes,
            agent_image_bytes_retained = agent_image_stats.retained_bytes,
            "Periodic workspace cleanup completed"
        );
        Ok(())
    }

    /// Whether a run in `session_id` gets the uncommitted-changes reminder. A
    /// throwaway one-shot run must not: the reminder would tell it to commit
    /// the user's work in progress in the real workspace. Neither may a quick
    /// chat, which works in the user's own checkout and leaves its changes for
    /// the user to review and commit.
    async fn commit_reminder_enabled_for(&self, workspace: &Workspace, session_id: Uuid) -> bool {
        !workspace.in_place
            && self.config.read().await.commit_reminder_enabled
            && matches!(
                Session::is_ephemeral(&self.db.pool, session_id).await,
                Ok(false)
            )
    }

    /// Delete any leftover ephemeral (spec-intake) workspaces from a prior run
    /// that crashed mid-generation. Keyed on the durable `ephemeral` flag, not a
    /// name, so it can never touch a real user workspace.
    async fn reap_ephemeral_workspaces(&self) {
        let ephemeral = match Workspace::find_ephemeral(&self.db.pool).await {
            Ok(ws) => ws,
            Err(e) => {
                tracing::warn!("Failed to query ephemeral workspaces for reaping: {}", e);
                return;
            }
        };
        for workspace in ephemeral {
            let workspace_id = workspace.id;
            match self
                .workspace_manager
                .load_managed_workspace(workspace)
                .await
            {
                Ok(managed) => match managed.prepare_deletion_context().await {
                    Ok(ctx) => {
                        if let Err(e) = managed.delete_record().await {
                            tracing::warn!(
                                "Failed to delete leftover ephemeral workspace {}: {}",
                                workspace_id,
                                e
                            );
                        }
                        WorkspaceManager::spawn_workspace_deletion_cleanup(ctx, true);
                        tracing::info!("Reaped leftover ephemeral workspace {}", workspace_id);
                    }
                    Err(e) => tracing::warn!(
                        "Failed to prepare deletion for ephemeral workspace {}: {}",
                        workspace_id,
                        e
                    ),
                },
                Err(e) => tracing::warn!(
                    "Failed to load ephemeral workspace {} for reaping: {}",
                    workspace_id,
                    e
                ),
            }
        }
    }

    fn spawn_workspace_cleanup(&self) {
        let container = self.clone();
        tokio::spawn(async move {
            // Reap leftover ephemeral workspaces first (after the orphan-execution
            // reconciliation that runs during server startup).
            container.reap_ephemeral_workspaces().await;

            container
                .workspace_manager
                .cleanup_orphan_workspaces()
                .await;

            let mut cleanup_interval =
                tokio::time::interval(tokio::time::Duration::from_secs(1800)); // 30 minutes
            loop {
                cleanup_interval.tick().await;
                tracing::info!("Starting periodic workspace cleanup...");
                container
                    .cleanup_expired_workspaces()
                    .await
                    .unwrap_or_else(|e| {
                        tracing::error!("Failed to clean up expired workspaces: {}", e)
                    });
            }
        });
    }

    /// Record the current HEAD commit for each repository as the "after" state.
    /// Errors are silently ignored since this runs after the main execution completes
    /// and failure should not block process finalization.
    async fn update_after_head_commits(&self, exec_id: Uuid) {
        if let Ok(ctx) = ExecutionProcess::load_context(&self.db.pool, exec_id).await {
            let workspace_root = self.workspace_to_current_dir(&ctx.workspace);
            for repo in &ctx.repos {
                let repo_path = workspace_root.join(&repo.name);
                if let Ok(head) = self.git().get_head_info(&repo_path) {
                    let _ = ExecutionProcessRepoState::update_after_head_commit(
                        &self.db.pool,
                        exec_id,
                        repo.id,
                        &head.oid,
                    )
                    .await;
                }
            }
        }
    }

    /// Starts the commit reminder as a follow-up turn of the same session when
    /// the finished turn's agent cannot carry it inside its own turn and
    /// changes are left. `false` means nothing was started and the turn is
    /// finalized as usual: no reminder is due, or it could not be started.
    async fn start_commit_reminder_turn(&self, ctx: &ExecutionContext) -> bool {
        let Ok(action) = ctx.execution_process.executor_action() else {
            return false;
        };
        let (Some(agent), Some(config), Some(container_ref)) = (
            action.base_executor(),
            action.executor_config().cloned(),
            ctx.workspace.container_ref.as_ref(),
        ) else {
            return false;
        };
        if !agent.commit_reminder_is_a_follow_up_turn()
            || !self
                .commit_reminder_enabled_for(&ctx.workspace, ctx.session.id)
                .await
        {
            return false;
        }
        let workspace_root = PathBuf::from(container_ref);
        let status = RepoContext::new(
            workspace_root.clone(),
            ctx.repos.iter().map(|repo| repo.name.clone()).collect(),
        )
        .check_uncommitted_changes()
        .await;
        let turn_prompt =
            CodingAgentTurn::find_by_execution_process_id(&self.db.pool, ctx.execution_process.id)
                .await
                .ok()
                .flatten()
                .and_then(|turn| turn.prompt);
        let configured = self
            .config
            .read()
            .await
            .commit_reminder_prompt
            .clone()
            .filter(|prompt| !prompt.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_COMMIT_REMINDER_PROMPT.to_string());
        let mut reminder = configured.clone();
        if workspace_root.is_dir()
            && let Ok(dir) = utils::path::ensure_scratch_dir(&workspace_root)
        {
            reminder.push_str(&scratch_commit_hint(&dir));
        }
        let Some(message) = commit_reminder_follow_up(
            agent,
            turn_prompt.as_deref(),
            &configured,
            &reminder,
            &status,
        ) else {
            return false;
        };
        let data = DraftFollowUpData {
            message,
            executor_config: config,
            handoff: false,
            autopilot_policy: false,
        };
        // Nothing queued starts ahead of the reminder.
        let hold = self.queued_message_service.hold_drain(ctx.session.id);
        let started = self
            .start_followup_for_session(&ctx.session, &ctx.workspace, &data, None)
            .await;
        drop(hold);
        match started {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(
                    "Could not start the commit reminder turn for session {}: {e}",
                    ctx.session.id
                );
                false
            }
        }
    }

    /// The message for the changes a run left uncommitted. A coding turn's
    /// message is drafted by its agent from the session, apart from the chat:
    /// the final reply is a report for the user (test results, status blocks,
    /// orchestration markers) and never becomes Git history. Without a usable
    /// draft the default message is used.
    async fn get_commit_message(
        &self,
        ctx: &ExecutionContext,
        workspace_root: &Path,
        changed: &[(Repo, PathBuf)],
    ) -> String {
        match ctx.execution_process.run_reason {
            ExecutionProcessRunReason::CodingAgent => {
                match self
                    .draft_commit_message(ctx, workspace_root, changed)
                    .await
                {
                    Some(message) => message,
                    None => default_agent_commit_message(ctx.workspace.id),
                }
            }
            ExecutionProcessRunReason::CleanupScript => {
                format!("Cleanup script changes for workspace {}", ctx.workspace.id)
            }
            _ => format!(
                "Changes from execution process {}",
                ctx.execution_process.id
            ),
        }
    }

    /// Asks the turn's agent for a commit message that follows the configured
    /// commit conventions, without adding to its conversation. `None` when the
    /// agent cannot generate text that way, generation fails, or the draft is
    /// not a commit message.
    async fn draft_commit_message(
        &self,
        ctx: &ExecutionContext,
        workspace_root: &Path,
        changed: &[(Repo, PathBuf)],
    ) -> Option<String> {
        let pool = &self.db.pool;
        let turn = CodingAgentTurn::find_by_execution_process_id(pool, ctx.execution_process.id)
            .await
            .ok()??;
        // Only the agents that answer inside the session need it.
        let session_id = turn.agent_session_id.unwrap_or_default();
        let action = ctx.execution_process.executor_action().ok()?;
        let config = action.executor_config()?.clone();
        let mut agent = ExecutorConfigs::get_cached().get_coding_agent(&config.profile_id())?;
        if config.has_overrides() {
            agent.apply_overrides(&config);
        }
        let prompts = CodingAgentTurn::find_prompts_by_session_id(pool, ctx.session.id)
            .await
            .unwrap_or_default();
        let issues = commit_message::explicit_issue_numbers(prompts.iter().map(String::as_str));
        let conventions = self
            .config
            .read()
            .await
            .commit_reminder_prompt
            .clone()
            .unwrap_or_else(|| DEFAULT_COMMIT_REMINDER_PROMPT.to_string());
        let repo_context = RepoContext::new(
            workspace_root.to_path_buf(),
            changed.iter().map(|(repo, _)| repo.name.clone()).collect(),
        );
        let changes = repo_context.check_uncommitted_changes().await;
        let instructions = commit_message::instructions(&conventions, &changes, &issues);
        let env = ExecutionEnv::new(repo_context, false, String::new());
        let draft = tokio::time::timeout(
            COMMIT_MESSAGE_TIMEOUT,
            agent.generate_commit_message(
                &action.effective_dir(workspace_root),
                &session_id,
                &instructions,
                &env,
            ),
        )
        .await;
        let draft = match draft {
            Ok(Ok(Some(draft))) => draft,
            Ok(Ok(None)) => return None,
            Ok(Err(e)) => {
                tracing::warn!(
                    "Commit message generation failed for execution {}: {}",
                    ctx.execution_process.id,
                    e
                );
                return None;
            }
            Err(_) => {
                tracing::warn!(
                    "Commit message generation timed out for execution {}",
                    ctx.execution_process.id
                );
                return None;
            }
        };
        let message = commit_message::sanitize(&draft, &issues);
        if message.is_none() {
            tracing::warn!(
                "Discarded a generated commit message that was not a commit message for execution {}",
                ctx.execution_process.id
            );
        }
        message
    }

    /// Check which repos have uncommitted changes. Fails if any repo is inaccessible.
    fn check_repos_for_changes(
        &self,
        workspace_root: &Path,
        repos: &[Repo],
    ) -> Result<Vec<(Repo, PathBuf)>, ContainerError> {
        let git = GitService::new();
        let mut repos_with_changes = Vec::new();

        for repo in repos {
            let worktree_path = workspace_root.join(&repo.name);

            match git.get_worktree_status(&worktree_path) {
                Ok(ws) if !ws.entries.is_empty() => {
                    repos_with_changes.push((repo.clone(), worktree_path));
                }
                Ok(_) => {
                    tracing::debug!("No changes in repo '{}'", repo.name);
                }
                Err(e) => {
                    return Err(ContainerError::Other(anyhow!(
                        "Pre-flight check failed for repo '{}': {}",
                        repo.name,
                        e
                    )));
                }
            }
        }

        Ok(repos_with_changes)
    }

    async fn has_commits_from_execution(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<bool, ContainerError> {
        let workspace_root = self.workspace_to_current_dir(&ctx.workspace);

        let repo_states = ExecutionProcessRepoState::find_by_execution_process_id(
            &self.db.pool,
            ctx.execution_process.id,
        )
        .await?;

        for repo in &ctx.repos {
            let repo_path = workspace_root.join(&repo.name);
            let current_head = self.git().get_head_info(&repo_path).ok().map(|h| h.oid);

            let before_head = repo_states
                .iter()
                .find(|s| s.repo_id == repo.id)
                .and_then(|s| s.before_head_commit.clone());

            if current_head != before_head {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Commit changes to each repo. Logs failures but continues with other repos.
    fn commit_repos(&self, repos_with_changes: Vec<(Repo, PathBuf)>, message: &str) -> bool {
        let mut any_committed = false;

        for (repo, worktree_path) in repos_with_changes {
            tracing::debug!(
                "Committing changes for repo '{}' at {:?}",
                repo.name,
                &worktree_path
            );

            match self.git().commit(&worktree_path, message) {
                Ok(true) => {
                    any_committed = true;
                    tracing::info!("Committed changes in repo '{}'", repo.name);
                }
                Ok(false) => {
                    tracing::warn!("No changes committed in repo '{}' (unexpected)", repo.name);
                }
                Err(e) => {
                    tracing::warn!("Failed to commit in repo '{}': {}", repo.name, e);
                }
            }
        }

        any_committed
    }

    /// Spawn a background task that polls the child process for completion and
    /// cleans up the execution entry when it exits. `drain_hold` is released
    /// once this process's completion handling is done, and the queue is then
    /// rechecked.
    fn spawn_exit_monitor(
        &self,
        exec_id: &Uuid,
        session_id: Uuid,
        exit_signal: Option<ExecutorExitSignal>,
        drain_hold: Option<DrainHold>,
    ) -> JoinHandle<()> {
        let exec_id = *exec_id;
        let child_store = self.child_store.clone();
        let msg_stores = self.msg_stores.clone();
        let db = self.db.clone();
        let container = self.clone();

        let mut process_exit_rx = self.spawn_os_exit_watcher(exec_id);

        tokio::spawn(async move {
            let mut exit_signal_future = exit_signal
                .map(|rx| rx.boxed()) // wait for result
                .unwrap_or_else(|| std::future::pending().boxed()); // no signal, stall forever

            let status_result: std::io::Result<std::process::ExitStatus>;
            let should_kill_process_group;

            // Wait for process to exit, or exit signal from executor
            tokio::select! {
                // Exit signal with result.
                // Some coding agent processes do not automatically exit after processing the user request; instead the executor
                // signals when processing has finished to gracefully kill the process.
                exit_result = &mut exit_signal_future => {
                    // Map the exit result to appropriate exit status
                    status_result = match exit_result {
                        Ok(ExecutorExitResult::Success) => Ok(success_exit_status()),
                        Ok(ExecutorExitResult::Failure) => Ok(failure_exit_status()),
                        Err(_) => Ok(success_exit_status()), // Channel closed, assume success
                    };
                    should_kill_process_group = true;
                }
                // Process exit
                exit_status_result = &mut process_exit_rx => {
                    status_result = exit_status_result.unwrap_or_else(|e| Err(std::io::Error::other(e)));
                    should_kill_process_group = false;
                }
            }

            let (exit_code, status) = match status_result {
                Ok(exit_status) => {
                    let code = exit_status.code().unwrap_or(-1) as i64;
                    let status = if exit_status.success() {
                        ExecutionProcessStatus::Completed
                    } else {
                        ExecutionProcessStatus::Failed
                    };
                    (Some(code), status)
                }
                Err(_) => (None, ExecutionProcessStatus::Failed),
            };

            // Terminal status is the UI boundary; session finalization is the
            // follow-up readiness boundary. Publish completion first so process
            // shutdown and final log draining do not keep the visible turn live.
            container
                .session_finalization
                .mark_active(session_id, exec_id)
                .await;
            let completion: Result<_, ContainerError> = async {
                if !ExecutionProcess::update_completion_if_running(
                    &db.pool, exec_id, status, exit_code,
                )
                .await?
                {
                    return Ok(None);
                }
                ExecutionProcess::find_by_id(&db.pool, exec_id)
                    .await?
                    .ok_or_else(|| {
                        ContainerError::Other(anyhow!(
                            "Execution process {exec_id} disappeared after completion"
                        ))
                    })
                    .map(Some)
            }
            .await;
            match completion {
                Ok(Some(process)) => {
                    if let Err(e) = container
                        .events
                        .publish_execution_process_update(&process)
                        .await
                    {
                        tracing::error!("Failed to publish execution process completion: {}", e);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!("Failed to update execution process completion: {}", e);
                }
            }

            if should_kill_process_group
                && let Some(child_lock) = child_store.read().await.get(&exec_id).cloned()
            {
                let mut child = child_lock.write().await;
                if let Err(err) = command::kill_process_group(&mut child).await {
                    tracing::error!(
                        "Failed to kill process group after exit signal: {} {}",
                        exec_id,
                        err
                    );
                }
            }

            // Drain the (otherwise detached) stdout/stderr forwarder into the
            // MsgStore before any post-completion step reads this process's logs
            // (turn summary, rate-limit detection, vibe cleanup-failure log).
            if tokio::time::timeout(
                OUTPUT_DRAIN_TIMEOUT,
                container.output_pipeline.wait_until_ready(exec_id),
            )
            .await
            .is_err()
            {
                tracing::warn!(%exec_id, "Output pipeline never became ready; finalizing without it");
            }
            if let Some(forwarder) = container.take_forwarder_handle(&exec_id).await {
                let _ = tokio::time::timeout(FORWARDER_DRAIN_TIMEOUT, forwarder).await;
            }
            if let Some(msg_store) = msg_stores.read().await.get(&exec_id).cloned() {
                msg_store.push_finished();
            }
            let deadline = tokio::time::Instant::now() + OUTPUT_DRAIN_TIMEOUT;
            for handle in container.take_normalizer_handles(&exec_id).await {
                join_or_abort(handle, deadline, exec_id, "Log normalizer").await;
            }

            // All derived metadata is now in MsgStore. Terminate and join the
            // independent storage consumer before opening the follow-up barrier.
            let db_stream_handle = container.take_db_stream_handle(&exec_id).await;
            if let Some(msg_store) = msg_stores.read().await.get(&exec_id).cloned() {
                msg_store.push(LogMsg::StorageFinished);
            }
            if let Some(handle) = db_stream_handle {
                let deadline = tokio::time::Instant::now() + OUTPUT_DRAIN_TIMEOUT;
                join_or_abort(handle, deadline, exec_id, "Log storage").await;
            }
            container.output_pipeline.remove(exec_id).await;
            container
                .session_finalization
                .mark_ready(session_id, exec_id)
                .await;

            // Ephemeral workspaces (spec-intake) and ephemeral sessions (one-shot
            // runs such as PR text generation in a real workspace) are
            // throwaway: skip ALL normal finalize side effects — session
            // summary, rate-limit auto-resume, commit, next-action, queued
            // follow-ups, task finalize, vibe orchestration, analytics, and
            // remote sync. Completion status was already persisted above, and
            // the MsgStore/stream teardown below still runs regardless (the
            // one-shot routes read the agent's final message from the MsgStore
            // before it is dropped). Read after the context, so a session the
            // route deletes in between counts as throwaway, not as a user turn.
            if let Ok(ctx) = ExecutionProcess::load_context(&db.pool, exec_id).await
                && !ctx.workspace.ephemeral
                && matches!(Session::is_ephemeral(&db.pool, session_id).await, Ok(false))
            {
                // Update executor session summary if available
                if let Err(e) = container.update_executor_session_summary(&exec_id).await {
                    tracing::warn!("Failed to update executor session summary: {}", e);
                }

                // Index this turn's conversation for MCP session search. The
                // normalizer handles were joined above, so the MsgStore
                // history is final at this point.
                if matches!(
                    ctx.execution_process.run_reason,
                    ExecutionProcessRunReason::CodingAgent
                ) {
                    let action = ctx.execution_process.executor_action().ok().cloned();
                    let store = msg_stores.read().await.get(&exec_id).cloned();
                    if let Some(store) = store {
                        let patches = store
                            .get_history()
                            .into_iter()
                            .filter_map(|msg| match msg {
                                LogMsg::JsonPatch(patch) => Some(patch),
                                _ => None,
                            })
                            .collect();
                        let rows =
                            session_message_indexer::index_rows_blocking(action, patches).await;
                        if let Err(e) = SessionMessageIndex::rebuild_for_execution(
                            &db.pool,
                            session_id,
                            exec_id,
                            ctx.execution_process.created_at,
                            &rows,
                        )
                        .await
                        {
                            tracing::warn!(
                                "Failed to index session messages for {}: {}",
                                exec_id,
                                e
                            );
                        }
                    }
                }

                // If this execution stopped because a usage rate limit was
                // reached and the session opted into auto-resume, schedule a
                // deferred "continue" follow-up for once the limit resets.
                let rate_limit_resume_scheduled =
                    match container.maybe_schedule_rate_limit_resume(&ctx).await {
                        Ok(scheduled) => scheduled,
                        Err(e) => {
                            tracing::warn!("Failed to schedule rate-limit auto-resume: {}", e);
                            false
                        }
                    };

                if !rate_limit_resume_scheduled
                    && let Err(e) = container
                        .handle_execution_post_completion(&ctx, exit_code)
                        .await
                {
                    tracing::error!("Failed to run post-completion handling: {}", e);
                }

                if rate_limit_resume_scheduled {
                    tracing::info!(
                        "Skipping finalization for execution {} while rate-limit auto-resume is pending",
                        ctx.execution_process.id
                    );
                }

                // Sync workspace to remote after CodingAgent execution. This
                // also backfills the cloud row if the one-shot link at creation
                // never succeeded, so issue-linked workspaces self-heal instead
                // of staying invisible on the issue board.
                if matches!(
                    &ctx.execution_process.run_reason,
                    ExecutionProcessRunReason::CodingAgent
                ) && let Some(client) = &container.remote_client
                {
                    let client = client.clone();
                    let pool = container.db.pool.clone();
                    let git = container.git.clone();
                    let workspace_id = ctx.workspace.id;
                    tokio::spawn(async move {
                        // Re-read for the current name/archived/task_id.
                        let workspace = match Workspace::find_by_id(&pool, workspace_id).await {
                            Ok(Some(workspace)) => workspace,
                            Ok(None) => return,
                            Err(e) => {
                                tracing::error!(
                                    "Failed to load workspace {} for remote sync: {}",
                                    workspace_id,
                                    e
                                );
                                return;
                            }
                        };
                        remote_sync::sync_or_create_linked_workspace(
                            &client, &pool, &git, &workspace,
                        )
                        .await;
                    });
                }

                // This process's own drain (finalize, steer, rate-limit
                // deferral) is done. A message queued after it looked at the
                // queue — or one a parallel setup script was blocking — has
                // nobody else to start it.
                if let Some(hold) = drain_hold {
                    drop(hold);
                    if let Err(e) = container.resume_deferred_finalization(session_id).await {
                        tracing::error!("Failed to resume deferred finalization: {e}");
                    }
                    if let Err(e) = container
                        .drain_queue_if_idle(&ctx.session, &ctx.workspace)
                        .await
                    {
                        tracing::error!("Failed to start queued follow-up: {}", e);
                    }
                }
            }

            // Now that commit/next-action/finalization steps for this process are complete,
            // capture the HEAD OID as the definitive "after" state (best-effort).
            container.update_after_head_commits(exec_id).await;

            if let Some(msg_arc) = msg_stores.write().await.remove(&exec_id) {
                msg_arc.push_finished();
            }

            // SIGKILL any orphaned children (e.g. MCP servers) still in the
            // process group. The executor itself is already done — either it
            // exited naturally or was killed in the exit-signal branch above.
            if let Some(child_lock) = child_store.read().await.get(&exec_id).cloned() {
                let mut child = child_lock.write().await;
                let _ = child.start_kill();
            }
            child_store.write().await.remove(&exec_id);
            container.remove_subagent_handle(&exec_id).await;
        })
    }

    fn spawn_os_exit_watcher(
        &self,
        exec_id: Uuid,
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<std::process::ExitStatus>> {
        let (tx, rx) = tokio::sync::oneshot::channel::<std::io::Result<std::process::ExitStatus>>();
        let child_store = self.child_store.clone();
        tokio::spawn(async move {
            loop {
                let child_lock = {
                    let map = child_store.read().await;
                    map.get(&exec_id).cloned()
                };
                if let Some(child_lock) = child_lock {
                    let mut child_handler = child_lock.write().await;
                    match child_handler.try_wait() {
                        Ok(Some(status)) => {
                            let _ = tx.send(Ok(status));
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                } else {
                    let _ = tx.send(Err(io::Error::other(format!(
                        "Child handle missing for {exec_id}"
                    ))));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        rx
    }

    fn dir_name_from_workspace(workspace_id: &Uuid, task_title: &str) -> String {
        let task_title_id = git_branch_id(task_title);
        format!("{}-{}", short_uuid(workspace_id), task_title_id)
    }

    async fn track_child_msgs_in_store(
        &self,
        id: Uuid,
        child: &mut AsyncGroupChild,
    ) -> Result<(), ContainerError> {
        let store = self
            .get_msg_store_by_id(&id)
            .await
            .ok_or_else(|| ContainerError::Other(anyhow!("MsgStore not found for execution")))?;
        let out = child.inner().stdout.take().expect("no stdout");
        let err = child.inner().stderr.take();

        let out = decoded_log_stream(out, LogMsg::Stdout);
        let err =
            futures::stream::iter(err).flat_map(|err| decoded_log_stream(err, LogMsg::Stderr));

        // If you have a JSON Patch source, map it to LogMsg::JsonPatch too, then select all three.

        // Merge and forward into the store
        let merged = select(out, err); // Stream<Item = Result<LogMsg, io::Error>>
        let handle = store.clone().spawn_forwarder(merged);
        self.add_forwarder_handle(id, handle).await;
        Ok(())
    }

    /// Create a live diff log stream for ongoing attempts for WebSocket
    /// Returns a stream that owns the filesystem watcher - when dropped, watcher is cleaned up
    async fn create_live_diff_stream(
        &self,
        args: diff_stream::DiffStreamArgs,
    ) -> Result<DiffStreamHandle, ContainerError> {
        diff_stream::create(args)
            .await
            .map_err(|e| ContainerError::Other(anyhow!("{e}")))
    }

    /// Extract the last assistant message from the MsgStore history
    fn extract_last_assistant_message(&self, exec_id: &Uuid) -> Option<String> {
        // Get the MsgStore for this execution
        let msg_stores = self.msg_stores.try_read().ok()?;
        let msg_store = msg_stores.get(exec_id)?;

        // Get the history and scan in reverse for the last assistant message
        let history = msg_store.get_history();

        const MAX_SUMMARY_LENGTH: usize = 4096;
        let cap = |content: &str| {
            if content.len() > MAX_SUMMARY_LENGTH {
                let truncated = truncate_to_char_boundary(content, MAX_SUMMARY_LENGTH);
                format!("{truncated}...")
            } else {
                content.to_string()
            }
        };
        // History keeps every streamed snapshot of an entry; only the latest
        // counts, or a half-streamed fence would pass for prose.
        let mut seen = HashSet::new();
        for msg in history.iter().rev() {
            if let LogMsg::JsonPatch(patch) = msg
                && let Some((index, entry)) = extract_normalized_entry_from_patch(patch)
                && seen.insert(index)
                && matches!(entry.entry_type, NormalizedEntryType::AssistantMessage)
            {
                // The live summary block is workspace state, not prose.
                let content = executors::logs::status_note::strip_blocks(&entry.content);
                if !vibe_orchestrator::strip_result_sentinel(&content)
                    .trim()
                    .is_empty()
                {
                    return Some(cap(&content));
                }
                // A final message holding only the summary (and perhaps the
                // result sentinel): the summary itself describes the turn.
                if let Some(block) =
                    executors::logs::status_note::extract_last_block(&entry.content)
                {
                    return Some(cap(&block.text));
                }
            }
        }

        None
    }

    /// Like [`extract_last_assistant_message`] but returns the full, untruncated
    /// content. Used for `VIBE_RESULT:` sentinel parsing, where a trailing line
    /// must not be dropped by the 4096-char summary cap.
    fn extract_last_assistant_message_full(&self, exec_id: &Uuid) -> Option<String> {
        let msg_stores = self.msg_stores.try_read().ok()?;
        let msg_store = msg_stores.get(exec_id)?;
        Self::last_assistant_message_full_from_msgs(&msg_store.get_history())
    }

    /// The newest assistant message without its summary blocks. A message
    /// holding only a block is still the last one: a sentinel it lacks must not
    /// be taken from an earlier message of the turn.
    fn last_assistant_message_full_from_msgs(msgs: &[LogMsg]) -> Option<String> {
        // Only an entry's latest streamed snapshot counts.
        let mut seen = HashSet::new();
        for msg in msgs.iter().rev() {
            if let LogMsg::JsonPatch(patch) = msg
                && let Some((index, entry)) = extract_normalized_entry_from_patch(patch)
                && seen.insert(index)
                && matches!(entry.entry_type, NormalizedEntryType::AssistantMessage)
                && !entry.content.trim().is_empty()
            {
                return Some(executors::logs::status_note::strip_blocks(&entry.content));
            }
        }
        None
    }

    /// Update the coding agent turn summary with the final assistant message
    async fn update_executor_session_summary(&self, exec_id: &Uuid) -> Result<(), anyhow::Error> {
        // Check if there's a coding agent turn for this execution process
        let turn = CodingAgentTurn::find_by_execution_process_id(&self.db.pool, *exec_id).await?;

        if let Some(turn) = turn {
            // Only update if summary is not already set
            if turn.summary.is_none() {
                if let Some(summary) = self.extract_last_assistant_message(exec_id) {
                    CodingAgentTurn::update_summary(&self.db.pool, *exec_id, &summary).await?;
                } else {
                    tracing::debug!("No assistant message found for execution {}", exec_id);
                }
            }
        }

        Ok(())
    }

    /// Copy project files and workspace attachments to the workspace.
    /// Skips files that already exist (fast no-op if all exist).
    async fn copy_files_and_images(
        &self,
        workspace_dir: &Path,
        workspace: &Workspace,
    ) -> Result<(), ContainerError> {
        let repos = WorkspaceRepo::find_repos_with_copy_files(&self.db.pool, workspace.id).await?;

        for repo in &repos {
            if let Some(copy_files) = &repo.copy_files
                && !copy_files.trim().is_empty()
            {
                let worktree_path = workspace_dir.join(&repo.name);
                self.copy_project_files(&repo.path, &worktree_path, copy_files)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(
                            "Failed to copy project files for repo '{}': {}",
                            repo.name,
                            e
                        );
                    });
            }
        }

        self.copy_workspace_attachments(workspace_dir, workspace)
            .await
    }

    /// Copy this workspace's attachments into `<dir>/.vibe-attachments/`, which
    /// carries its own `.gitignore` (`*`) so it stays invisible to git — the same
    /// place agent-produced images are written.
    async fn copy_workspace_attachments(
        &self,
        workspace_dir: &Path,
        workspace: &Workspace,
    ) -> Result<(), ContainerError> {
        let agent_working_dir = Session::find_latest_by_workspace_id(&self.db.pool, workspace.id)
            .await?
            .and_then(|session| session.agent_working_dir);

        if let Err(e) = self
            .file_service
            .copy_files_by_workspace_to_worktree(
                workspace_dir,
                workspace.id,
                agent_working_dir.as_deref(),
            )
            .await
        {
            tracing::warn!("Failed to copy workspace files to workspace: {}", e);
        }

        Ok(())
    }

    /// Create workspace-level CLAUDE.md and AGENTS.md files that import from each repo.
    /// Uses the @import syntax to reference each repo's config files.
    /// Skips creating files if they already exist or if no repos have the source file.
    async fn create_workspace_config_files(
        workspace_dir: &Path,
        repos: &[Repo],
    ) -> Result<(), ContainerError> {
        const CONFIG_FILES: [&str; 2] = ["CLAUDE.md", "AGENTS.md"];

        for config_file in CONFIG_FILES {
            let workspace_config_path = workspace_dir.join(config_file);

            if workspace_config_path.exists() {
                tracing::trace!(
                    "Workspace config file {} already exists, skipping",
                    config_file
                );
                continue;
            }

            let mut import_lines = Vec::new();
            for repo in repos {
                let repo_config_path = workspace_dir.join(&repo.name).join(config_file);
                if repo_config_path.exists() {
                    import_lines.push(format!("@{}/{}", repo.name, config_file));
                }
            }

            if import_lines.is_empty() {
                tracing::trace!(
                    "No repos have {}, skipping workspace config creation",
                    config_file
                );
                continue;
            }

            let content = import_lines.join("\n") + "\n";
            if let Err(e) = tokio::fs::write(&workspace_config_path, &content).await {
                tracing::warn!(
                    "Failed to create workspace config file {}: {}",
                    config_file,
                    e
                );
                continue;
            }

            tracing::info!(
                "Created workspace {} with {} import(s)",
                config_file,
                import_lines.len()
            );
        }

        Ok(())
    }

    /// Conservative wait before auto-resuming a rate-limited session when the
    /// agent does not report an exact reset time. Sized to the common 5-hour
    /// usage window plus a small margin; if the limit is still active on resume,
    /// a new schedule is created and we wait again.
    const RATE_LIMIT_RESUME_DELAY_SECS: i64 = 5 * 60 * 60 + 5 * 60;
    /// Follow-up sent by the rate-limit watcher for both resume kinds. Also the
    /// marker [`Self::recent_capacity_retries`] counts, so the scheduled row and
    /// the bound must keep using the same word.
    const RESUME_PROMPT: &'static str = "continue";
    /// Provider capacity errors clear in seconds-to-minutes, unlike a usage
    /// limit which resets hours out.
    const CAPACITY_RETRY_DELAY_SECS: i64 = 60;
    /// Auto-resume retries already started for this session within
    /// [`Self::CAPACITY_RETRY_WINDOW_MINS`] that stop further capacity retries.
    const CAPACITY_MAX_RETRIES: usize = 2;
    const CAPACITY_RETRY_WINDOW_MINS: i64 = 30;

    /// Record a usage limit or capacity error that ended this run as a
    /// `session.rate_limited` journal event and, when the session has
    /// auto-resume enabled, schedule an automatic "continue" follow-up. A usage
    /// limit uses the agent-reported reset time when present and in the future,
    /// otherwise a conservative estimate; a capacity error retries shortly.
    async fn maybe_schedule_rate_limit_resume(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<bool, ContainerError> {
        if !matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent
        ) {
            return Ok(false);
        }

        // Look for a rate-limit entry emitted by the executor when a usage
        // limit was reached during this execution. Prefer the in-memory
        // MsgStore because the exit monitor runs before DB log streaming is
        // flushed; falling back to DB logs keeps this usable for unusual paths
        // where the store has already gone away.
        let msgs = if let Some(store) = self.get_msg_store_by_id(&ctx.execution_process.id).await {
            store.get_history()
        } else {
            let records =
                ExecutionProcessLogs::find_by_execution_id(&self.db.pool, ctx.execution_process.id)
                    .await?;
            match ExecutionProcessLogs::parse_logs(&records) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("Failed to parse logs for rate-limit detection: {}", e);
                    return Ok(false);
                }
            }
        };

        let usage_limit = Self::rate_limit_reset_hint_from_msgs(&msgs);
        // Not a usage limit: the provider may have reported the model at
        // capacity, which is transient. The process status is no help here —
        // codex reports the capacity failure as a failed *turn* while its
        // app-server still exits 0, so the run lands as `Completed` and the
        // logged error is the only signal.
        let capacity = usage_limit.is_none() && Self::capacity_error_in_msgs(&msgs);
        if usage_limit.is_none() && !capacity {
            return Ok(false);
        }

        let auto_resume = ctx.session.auto_resume_enabled;
        let resume_at = match (&usage_limit, auto_resume) {
            (_, false) => None,
            (Some(reset_hint), true) => {
                Some(Self::resume_at_from_hint(reset_hint.as_deref(), Utc::now()))
            }
            (None, true) => (self.recent_capacity_retries(ctx.session.id).await?
                < Self::CAPACITY_MAX_RETRIES)
                .then(|| Utc::now() + chrono::Duration::seconds(Self::CAPACITY_RETRY_DELAY_SECS)),
        };
        // Whether or not a resume is scheduled, an agent watching the journal
        // learns the run stopped on a limit and what will happen next.
        agent_journal::publish(
            "session.rate_limited",
            Some(ctx.workspace.id),
            Some(ctx.session.id),
            Some(ctx.execution_process.id),
            serde_json::json!({
                "reason": if capacity { "capacity" } else { "usage_limit" },
                "resets_at": usage_limit.clone().flatten(),
                "auto_resume": auto_resume,
                "resume_at": resume_at,
            }),
        );
        // The Autopilot's own events are dropped by automation (it is the one
        // that would act on them), so its limit goes to the user directly.
        if ctx.workspace.autopilot {
            let what = if capacity {
                "the model is at capacity".to_string()
            } else {
                format!(
                    "a usage limit was reached{}",
                    usage_limit
                        .clone()
                        .flatten()
                        .map(|reset| format!(" (resets {reset})"))
                        .unwrap_or_default()
                )
            };
            let next = match resume_at {
                Some(at) => format!("Auto-resume is scheduled for {at}."),
                None if auto_resume => "Auto-resume retries are exhausted.".to_string(),
                None => "Auto-resume is off for this session.".to_string(),
            };
            self.notification_service
                .notify_raw(
                    "Autopilot stopped on a usage limit",
                    &format!("The Autopilot's turn stopped because {what}. {next}"),
                    ctx.workspace.id,
                    format!("autopilot-rate-limit:{}", ctx.execution_process.id),
                    false,
                )
                .await;
        }
        let Some(resume_at) = resume_at else {
            return Ok(false);
        };

        PendingRateLimitResume::upsert(
            &self.db.pool,
            ctx.session.id,
            ctx.execution_process.id,
            resume_at,
            Self::RESUME_PROMPT,
        )
        .await
        .map_err(|e| ContainerError::Other(e.into()))?;

        tracing::info!(
            "Scheduled rate-limit auto-resume for session {} (execution {}) at {}",
            ctx.session.id,
            ctx.execution_process.id,
            resume_at
        );
        Ok(true)
    }

    /// Pick the resume time: the agent-reported reset (as RFC3339) plus a 60s
    /// margin when present and still in the future, otherwise a conservative
    /// fallback. `now` is a parameter so the choice is unit-testable.
    fn resume_at_from_hint(
        reset_hint: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> chrono::DateTime<Utc> {
        reset_hint
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc) + chrono::Duration::seconds(60))
            .filter(|dt| *dt > now)
            .unwrap_or_else(|| now + chrono::Duration::seconds(Self::RATE_LIMIT_RESUME_DELAY_SECS))
    }

    fn rate_limit_reset_hint_from_msgs(msgs: &[LogMsg]) -> Option<Option<String>> {
        let mut limit_reached = false;
        let mut reset_hint: Option<String> = None;

        for msg in msgs {
            if let LogMsg::JsonPatch(patch) = msg
                && let Some((_, entry)) = extract_normalized_entry_from_patch(patch)
                && let NormalizedEntryType::RateLimitInfo(info) = &entry.entry_type
                && info.limit_reached
            {
                limit_reached = true;
                if info.resets_at.is_some() {
                    reset_hint = info.resets_at.clone();
                }
            }
        }

        limit_reached.then_some(reset_hint)
    }

    /// True when the run logged the provider's transient capacity error (e.g.
    /// codex's `Error: Selected model is at capacity`). Only error entries
    /// count, so an agent merely quoting the phrase can't trigger a retry.
    fn capacity_error_in_msgs(msgs: &[LogMsg]) -> bool {
        msgs.iter().any(|msg| {
            let LogMsg::JsonPatch(patch) = msg else {
                return false;
            };
            extract_normalized_entry_from_patch(patch).is_some_and(|(_, entry)| {
                matches!(entry.entry_type, NormalizedEntryType::ErrorMessage { .. })
                    && entry.content.to_lowercase().contains("is at capacity")
            })
        })
    }

    /// Auto-resume retries already started for this session. The watcher starts
    /// each one as a coding-agent follow-up carrying [`Self::RESUME_PROMPT`], so
    /// counting those bounds capacity retries without a schema change. A user
    /// typing the same word only makes the bound stricter.
    async fn recent_capacity_retries(&self, session_id: Uuid) -> Result<usize, ContainerError> {
        let since = Utc::now() - chrono::Duration::minutes(Self::CAPACITY_RETRY_WINDOW_MINS);
        Ok(
            ExecutionProcess::find_by_session_id(&self.db.pool, session_id, false)
                .await?
                .iter()
                .filter(|p| {
                    p.created_at >= since
                        && matches!(p.run_reason, ExecutionProcessRunReason::CodingAgent)
                        && matches!(
                            p.executor_action().map(ExecutorAction::typ),
                            Ok(ExecutorActionType::CodingAgentFollowUpRequest(r))
                                if r.prompt == Self::RESUME_PROMPT
                        )
                })
                .count(),
        )
    }

    /// Decide how to wrap up a finished execution. Pure so the terminal-turn
    /// branching — notably that a "no changes made" turn must still drain its
    /// queued follow-up rather than only finalizing — can be unit-tested without
    /// DB/IO.
    ///
    /// - `success_or_cleanup`: coding agent completed ok, or a cleanup script
    ///   finished — i.e. we're in the commit/next-action block.
    /// - `should_start_next`: a next action should run (changes were made, or a
    ///   non-coding-agent run). Only meaningful when `success_or_cleanup`.
    /// - `should_finalize`: [`Self::should_finalize`] verdict for this ctx.
    /// - `has_chained_follow_up`: a chained `next_action` exists.
    fn plan_post_completion(
        success_or_cleanup: bool,
        should_start_next: bool,
        should_finalize: bool,
        has_chained_follow_up: bool,
    ) -> PostCompletionPlan {
        // Finalizing here (a failed or stopped cleanup with more cleanups
        // chained) ends the chain: the rest would finalize it again on exit.
        let start_next = success_or_cleanup && should_start_next && !should_finalize;
        // "No changes made" early-finalize: we bypass the normal flow (no next
        // action runs), so this is the terminal turn and MUST drain the queue.
        // It wins over `should_finalize` (mirrors the old `already_finalized`).
        let no_changes_finalize = success_or_cleanup && !should_start_next;
        let finalize_with_queue = if no_changes_finalize {
            // Terminal turn with no chained follow-up by construction.
            Some(false)
        } else if should_finalize {
            Some(has_chained_follow_up)
        } else {
            None
        };
        PostCompletionPlan {
            start_next,
            log_skip_cleanup: no_changes_finalize,
            finalize_with_queue,
        }
    }

    async fn handle_execution_post_completion(
        &self,
        ctx: &ExecutionContext,
        exit_code: Option<i64>,
    ) -> Result<(), ContainerError> {
        // "Send now" / steer: this coding-agent turn was interrupted by a steer
        // request (the steer route killed it after pushing the steering message to
        // the front of the queue). Skip the normal commit / next-action / finalize
        // flow and immediately drain that front message as a follow-up so the
        // session continues from where it was. Any uncommitted partial work stays
        // on disk for the follow-up turn to build on and commit at its own
        // completion. Only coding-agent turns can be steered; the one-shot
        // `take_steering` flag distinguishes a steer-kill from a plain user stop
        // (which discards the queue). On a drain failure the message is back at
        // the front of the queue and we fall through to normal completion
        // handling so the turn still finalizes — keeping the queue, since this
        // kill was not a stop.
        let mut steer_start_failed = false;
        if matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent
        ) && let Some(steered_id) = self.queued_message_service.take_steering(ctx.session.id)
            && let Some(queued_msg) = self
                .queued_message_service
                .take_steered_or_front(ctx.session.id, steered_id)
        {
            tracing::info!(
                "Steer: starting interrupting follow-up for session {}",
                ctx.session.id
            );
            match self
                .start_queued_followup(&ctx.session, &ctx.workspace, queued_msg)
                .await
            {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => {
                    self.defer_finalization(ctx, false, true).await;
                    return Ok(());
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to start steered follow-up for session {}: {}; falling back to normal completion handling",
                        ctx.session.id,
                        e
                    );
                    steer_start_failed = true;
                }
            }
        }

        // vibe: capture the agent's `VIBE_RESULT:` self-report from the FULL
        // in-memory final message now — while the coding process's MsgStore is
        // still alive and before the truncated turn-summary path could drop a
        // trailing sentinel on a long wrap-up. Persisted for the finalize below
        // (or for the later cleanup-script finalize) to consume.
        self.vibe_capture_result(ctx).await;

        let success = matches!(
            ctx.execution_process.status,
            ExecutionProcessStatus::Completed
        ) && exit_code == Some(0);

        // Agents that end their process with the turn get the commit reminder
        // as a follow-up turn; that turn's own completion then commits what is
        // left, so this one is not finalized here.
        if success
            && matches!(
                ctx.execution_process.run_reason,
                ExecutionProcessRunReason::CodingAgent
            )
            && self.start_commit_reminder_turn(ctx).await
        {
            return Ok(());
        }

        let cleanup_done = matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CleanupScript
        ) && !matches!(
            ctx.execution_process.status,
            ExecutionProcessStatus::Running
        );

        let success_or_cleanup = success || cleanup_done;

        // Whether a chained next action should run. Committing changes is a side
        // effect, so it stays in the shell; only the resulting boolean feeds the
        // pure planner below.
        let should_start_next = if success_or_cleanup {
            // Commit changes (if any) and get feedback about whether changes were made
            let changes_committed = match self.try_commit_changes(ctx).await {
                Ok(committed) => committed,
                Err(e) => {
                    tracing::error!("Failed to commit changes after execution: {}", e);
                    // Treat commit failures as if changes were made to be safe
                    true
                }
            };

            if matches!(
                ctx.execution_process.run_reason,
                ExecutionProcessRunReason::CodingAgent
            ) {
                // Check if agent made commits OR if we just committed uncommitted changes
                changes_committed || self.has_commits_from_execution(ctx).await.unwrap_or(false)
            } else {
                true
            }
        } else {
            false
        };

        let has_chained_follow_up = ctx
            .execution_process
            .executor_action()
            .ok()
            .and_then(|action| action.next_action())
            .is_some();

        let plan = Self::plan_post_completion(
            success_or_cleanup,
            should_start_next,
            self.should_finalize(ctx),
            has_chained_follow_up,
        );

        if plan.start_next {
            // If the process exited successfully, start the next action
            if let Err(e) = self.try_start_next_action(ctx).await {
                tracing::error!("Failed to start next action after completion: {}", e);
                // The chain was left to the next action's exit, which may now
                // never come (`start_next` never comes with a finalize here).
                self.finalize_unstarted_next_action(ctx, &e).await;
            }
        }

        if plan.log_skip_cleanup {
            tracing::info!(
                "Skipping cleanup script for workspace {} - no changes made by coding agent",
                ctx.workspace.id
            );
        }

        // Drain any queued follow-up here for BOTH the no-changes early-finalize
        // path and the normal should_finalize path, so a queued message is never
        // left stuck in the in-memory queue when the cleanup script is skipped.
        if let Some(has_chained) = plan.finalize_with_queue {
            self.finalize_with_queued_followup(ctx, has_chained, steer_start_failed)
                .await;
        }

        Ok(())
    }

    /// Whether a session's queued follow-up should be executed (rather than
    /// discarded) given the terminal status of the just-finished execution.
    ///
    /// A successfully completed turn — including a "no changes made" turn that
    /// finalizes early without running the cleanup script — must still drain its
    /// queue; only failed or killed turns discard it (a failed cleanup holds it
    /// instead). Shared decision for both finalize paths in
    /// [`Self::finalize_with_queued_followup`].
    fn should_execute_queued_message(status: &ExecutionProcessStatus) -> bool {
        !matches!(
            status,
            ExecutionProcessStatus::Failed | ExecutionProcessStatus::Killed
        )
    }

    async fn defer_finalization(
        &self,
        ctx: &ExecutionContext,
        has_chained_follow_up: bool,
        keep_queue: bool,
    ) {
        self.deferred_finalizations.write().await.insert(
            ctx.session.id,
            DeferredFinalization {
                execution_process_id: ctx.execution_process.id,
                has_chained_follow_up,
                keep_queue,
            },
        );
    }

    async fn resume_deferred_finalization(&self, session_id: Uuid) -> Result<(), ContainerError> {
        if !self
            .deferred_finalizations
            .read()
            .await
            .contains_key(&session_id)
        {
            return Ok(());
        }
        let starting = self.lock_session_start(session_id).await;
        if self.queued_message_service.is_drain_held(session_id)
            || ExecutionProcess::has_running_non_dev_server_processes_for_session(
                &self.db.pool,
                session_id,
            )
            .await?
        {
            return Ok(());
        }
        let Some(pending) = self
            .deferred_finalizations
            .read()
            .await
            .get(&session_id)
            .copied()
        else {
            return Ok(());
        };
        let newer = ExecutionProcess::find_newer_coding_agent_processes(
            &self.db.pool,
            pending.execution_process_id,
        )
        .await?;
        let monitors = self.exit_monitor_handles.read().await;
        // A failed spawn has no monitor to take over completion.
        let superseded = newer.iter().any(|(id, status, exit_code)| {
            *status != ExecutionProcessStatus::Failed
                || exit_code.is_some()
                || monitors.contains_key(id)
        });
        drop(monitors);
        if superseded {
            self.deferred_finalizations
                .write()
                .await
                .remove(&session_id);
            return Ok(());
        }
        let ctx =
            ExecutionProcess::load_context(&self.db.pool, pending.execution_process_id).await?;
        self.deferred_finalizations
            .write()
            .await
            .remove(&session_id);
        let hold = self.queued_message_service.hold_drain(session_id);
        drop(starting);
        self.finalize_with_queued_followup(&ctx, pending.has_chained_follow_up, pending.keep_queue)
            .await;
        drop(hold);
        Ok(())
    }

    /// Terminal handling for a completed execution: consume the session's
    /// queued follow-up message if one is present (and the execution wasn't
    /// failed/killed), otherwise finalize the task. Also re-marks the coding
    /// agent turn unseen when this is the terminal turn (no chained or queued
    /// follow-up will run).
    ///
    /// Shared by the normal `should_finalize` path and the "no changes made"
    /// early-finalize path, so that a queued message is never left stuck in the
    /// in-memory queue when the cleanup script is skipped.
    ///
    /// `keep_queue`: a steer killed this turn but its message failed to start;
    /// the queue (with that message back in front) survives the kill.
    async fn finalize_with_queued_followup(
        &self,
        ctx: &ExecutionContext,
        has_chained_follow_up: bool,
        keep_queue: bool,
    ) {
        let mut started_queued_follow_up = false;

        // Only execute queued messages if the execution succeeded.
        // If it failed or was killed, discard the queue and finalize.
        let should_execute_queued =
            Self::should_execute_queued_message(&ctx.execution_process.status);

        // The coding turn's work stands; only its cleanup failed. Hold the
        // queue for the user rather than run it on top of the failure or drop
        // it: the drain below then finds nothing ready.
        let cleanup_failed =
            matches!(
                ctx.execution_process.run_reason,
                ExecutionProcessRunReason::CleanupScript
            ) && matches!(ctx.execution_process.status, ExecutionProcessStatus::Failed);
        if cleanup_failed {
            self.queued_message_service
                .hold_front(ctx.session.id, "Cleanup script failed".to_string());
        }

        if !should_execute_queued && !keep_queue && !cleanup_failed {
            // Execution failed or was killed - discard everything queued behind
            // it (not just the front of a multi-message queue) so no follow-ups
            // are left stranded to resurface on a later turn, then finalize. A
            // message sent after it ended isn't its to drop: the exit handler's
            // drain starts it.
            let discarded = self
                .queued_message_service
                .discard_queued_by(ctx.session.id, ctx.execution_process.completed_at)
                .await
                .unwrap_or_else(|error| {
                    tracing::error!(session_id = %ctx.session.id, %error, "Could not persist cancelled artifact requests");
                    Vec::new()
                });
            if !discarded.is_empty() {
                tracing::info!(
                    "Discarding {} queued message(s) for session {} due to execution status {:?}",
                    discarded.len(),
                    ctx.session.id,
                    ctx.execution_process.status
                );
            }
            self.finalize_task(ctx).await;
            self.vibe_on_finalize(ctx).await;
        } else if self
            .queued_message_service
            .ready_front(ctx.session.id)
            .is_some()
        {
            tracing::info!(
                "Found queued message for session {}, starting follow-up execution",
                ctx.session.id
            );

            // Execute the queued follow-up
            match self
                .start_next_queued_followup(&ctx.session, &ctx.workspace, true)
                .await
            {
                Ok(Some(_)) => started_queued_follow_up = true,
                Ok(None) => {
                    if self
                        .queued_message_service
                        .ready_front(ctx.session.id)
                        .is_some()
                    {
                        self.defer_finalization(ctx, has_chained_follow_up, keep_queue)
                            .await;
                        return;
                    }
                    self.finalize_task(ctx).await;
                    self.vibe_on_finalize(ctx).await;
                }
                Err(e) => {
                    tracing::error!("Failed to start queued follow-up: {}", e);
                    // Failed starts wait for the user; an unstarted automatic
                    // policy lookup stays runnable for the periodic retry.
                    self.finalize_task(ctx).await;
                    self.vibe_on_finalize(ctx).await;
                }
            }
        } else {
            self.finalize_task(ctx).await;
            self.vibe_on_finalize(ctx).await;
        }

        let should_mark_turn_unseen = matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent
        ) && !has_chained_follow_up
            && !started_queued_follow_up;

        if should_mark_turn_unseen
            && let Err(e) = CodingAgentTurn::mark_unseen_by_execution_process_id(
                &self.db.pool,
                ctx.execution_process.id,
            )
            .await
        {
            tracing::warn!(
                "Failed to mark coding agent turn unseen for execution {}: {}",
                ctx.execution_process.id,
                e
            );
        }
    }

    /// `ctx`'s next action failed to start. If no process of it got far enough
    /// to exit, nothing else will ever finalize this chain, so finalize it here
    /// as a failure — through the row the failed start left (its log holds the
    /// error; vibe reads it like a cleanup that ran and failed), or as `ctx`
    /// itself when not even that row was written. The queue is held: nothing
    /// runs on top of the failure, and its front waits for the user.
    async fn finalize_unstarted_next_action(&self, ctx: &ExecutionContext, error: &ContainerError) {
        let pool = &self.db.pool;
        // A process that did spawn finalizes the chain from its exit monitor.
        if ExecutionProcess::has_running_non_dev_server_processes_for_session(pool, ctx.session.id)
            .await
            .unwrap_or(true)
        {
            return;
        }
        self.queued_message_service.hold_front(
            ctx.session.id,
            format!("Previous step could not start: {error}"),
        );

        let failed_row = ExecutionProcess::find_by_session_id(pool, ctx.session.id, false)
            .await
            .unwrap_or_default()
            .into_iter()
            .rev()
            .find(|p| {
                p.id != ctx.execution_process.id
                    && p.created_at >= ctx.execution_process.created_at
                    && p.status == ExecutionProcessStatus::Failed
                    && p.run_reason != ExecutionProcessRunReason::DevServer
            });
        let failed_id = failed_row.map_or(ctx.execution_process.id, |p| p.id);
        let mut failed = match ExecutionProcess::load_context(pool, failed_id).await {
            Ok(failed) => failed,
            Err(e) => {
                tracing::error!("Failed to load context to finalize {}: {}", failed_id, e);
                return;
            }
        };
        failed.execution_process.status = ExecutionProcessStatus::Failed;
        self.finalize_task(&failed).await;
        self.vibe_on_finalize(&failed).await;
    }

    /// Capture the agent's `VIBE_RESULT:` self-report at coding completion from
    /// the full in-memory message and persist it on the run for the finalize to
    /// consume. Runs only for coding-agent completions; skips before any remote
    /// call unless an actual sentinel is present (non-vibe agents never emit
    /// one, since they don't receive the preamble).
    async fn vibe_capture_result(&self, ctx: &ExecutionContext) {
        if !matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent
        ) {
            return;
        }
        let Some(task_id) = ctx.workspace.task_id else {
            return;
        };
        let Some(message) = self.extract_last_assistant_message_full(&ctx.execution_process.id)
        else {
            return;
        };
        let Some(token) = parse_vibe_result(&message).as_token() else {
            return; // no sentinel → nothing to record (and no remote call)
        };
        let workspace_id = ctx.workspace.id;

        // Create the run (after a one-time remote vibe-check) only if it doesn't
        // exist yet; thereafter just update the token.
        match VibeRun::find_by_workspace_id(&self.db.pool, workspace_id).await {
            Ok(Some(run)) => {
                // Only the run's own turns report a result (as in
                // `vibe_on_finalize`): any while coding, the review session's
                // after that. A late completion of the original coding session
                // must not overwrite the review's verdict, and another
                // session's token would sit on the run until a turn of the
                // run's read it as its own.
                let phase = VibePhase::from_db_str(&run.phase).unwrap_or(VibePhase::Coding);
                if matches!(
                    phase,
                    VibePhase::Review | VibePhase::Merging | VibePhase::Blocked
                ) && run.review_session_id != Some(ctx.session.id)
                {
                    return;
                }
                // Once the merge has landed no finalize reads a sentinel, and
                // recording one would stamp a finished run as changed just
                // now: its `updated_at` is when it entered its phase.
                if matches!(
                    phase,
                    VibePhase::Done | VibePhase::Pushing | VibePhase::CreatingPr
                ) {
                    return;
                }
            }
            Ok(None) => {
                let Some(client) = self.remote_client.clone() else {
                    return;
                };
                if !matches!(client.auto_merge_check(workspace_id).await, Ok(true)) {
                    return;
                }
                if let Err(e) = VibeRun::get_or_create(&self.db.pool, workspace_id, task_id).await {
                    tracing::error!(
                        "vibe: get_or_create (capture) failed for {}: {}",
                        workspace_id,
                        e
                    );
                    return;
                }
            }
            Err(e) => {
                tracing::error!(
                    "vibe: find_by_workspace_id (capture) failed for {}: {}",
                    workspace_id,
                    e
                );
                return;
            }
        }
        if let Err(e) = VibeRun::set_last_result(&self.db.pool, workspace_id, Some(token)).await {
            tracing::warn!("vibe: set_last_result failed for {}: {}", workspace_id, e);
        }
    }

    /// The `vibe` workflow's hook at every terminal finalize: a turn of the
    /// run ended (its agent, or the cleanup chained after it), or a script
    /// failed. The run (created here for a `vibe` issue on its first turn)
    /// records it and reports it to the automation worker, which decides what
    /// comes next. Non-vibe issues are a no-op.
    pub async fn vibe_on_finalize(&self, ctx: &ExecutionContext) {
        // Dev-server / archive completions never participate.
        if matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::DevServer | ExecutionProcessRunReason::ArchiveScript
        ) {
            return;
        }
        let Some(task_id) = ctx.workspace.task_id else {
            return;
        };
        let workspace_id = ctx.workspace.id;

        // A run row exists only for vibe issues, so its presence is the cheap
        // local gate; only the first time we see this workspace do we pay a
        // remote vibe-check before creating it.
        let vibe_run = match VibeRun::find_by_workspace_id(&self.db.pool, workspace_id).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                let Some(client) = &self.remote_client else {
                    return;
                };
                match client.auto_merge_check(workspace_id).await {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(e) => {
                        tracing::warn!("vibe: auto_merge_check failed for {}: {}", workspace_id, e);
                        return;
                    }
                }
                match VibeRun::get_or_create(&self.db.pool, workspace_id, task_id).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::error!("vibe: get_or_create failed for {}: {}", workspace_id, e);
                        return;
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    "vibe: find_by_workspace_id failed for {}: {}",
                    workspace_id,
                    e
                );
                return;
            }
        };
        let phase = VibePhase::from_db_str(&vibe_run.phase).unwrap_or(VibePhase::Coding);
        // The run's turns: any while it is coding, its review session's after
        // that. Another session's, or the PR draft's once merged, are not.
        let runs_turn = match phase {
            VibePhase::Coding => true,
            VibePhase::Review | VibePhase::Merging | VibePhase::Blocked => {
                vibe_run.review_session_id == Some(ctx.session.id)
            }
            VibePhase::Pushing | VibePhase::CreatingPr | VibePhase::Done => false,
        };
        if runs_turn {
            self.vibe_report_turn(ctx, &vibe_run, phase).await;
        }
    }

    /// Report a finished turn of the run (or its failed cleanup) to the
    /// automation worker, which decides what comes next. The sentinel the
    /// turn reported goes into the event, and so off the run.
    async fn vibe_report_turn(&self, ctx: &ExecutionContext, vibe_run: &VibeRun, phase: VibePhase) {
        let pool = &self.db.pool;
        let workspace_id = ctx.workspace.id;
        let role = if phase == VibePhase::Coding {
            "coding"
        } else {
            "review"
        };
        let cleanup_failed =
            matches!(
                ctx.execution_process.run_reason,
                ExecutionProcessRunReason::CleanupScript
            ) && matches!(ctx.execution_process.status, ExecutionProcessStatus::Failed);
        let kind = if cleanup_failed {
            EVENT_CLEANUP_FAILED
        } else {
            EVENT_TURN_ENDED
        };
        let fields = serde_json::json!({
            "role": role,
            "result": vibe_run.last_result.as_deref().unwrap_or("none"),
            "status": ctx.execution_process.status,
            "run_reason": ctx.execution_process.run_reason,
            // Which of the worker's prompts started this turn (`plan_review`,
            // ...); null for one nobody prompted.
            "prompt": vibe_run.last_prompt,
        });
        if vibe_run.last_result.is_some() {
            let _ = VibeRun::set_last_result(pool, workspace_id, None).await;
        }
        if vibe_run.last_prompt.is_some() {
            let _ = VibeRun::set_last_prompt(pool, workspace_id, None).await;
        }
        if let Err(e) = emit_event(
            pool,
            workspace_id,
            vibe_run.generation,
            kind,
            Some(ctx.session.id),
            Some(ctx.execution_process.id),
            fields,
        )
        .await
        {
            tracing::error!("vibe: reporting the turn of {} failed: {}", workspace_id, e);
        }
    }

    /// The turn's prompt as the worker's `prompt_hook` rules extend it, or
    /// `None` to spawn the action as stored (no rule, no worker, a script or a
    /// native slash command).
    async fn apply_prompt_hooks(
        &self,
        workspace: &Workspace,
        process: &ExecutionProcess,
        action: &ExecutorAction,
    ) -> Option<ExecutorAction> {
        use services::services::prompt_hooks::{self, *};
        let (kind, prompt, config) = match action.typ() {
            ExecutorActionType::CodingAgentInitialRequest(r) => {
                ("initial", &r.prompt, &r.executor_config)
            }
            ExecutorActionType::CodingAgentFollowUpRequest(r) => {
                ("follow_up", &r.prompt, &r.executor_config)
            }
            ExecutorActionType::ReviewRequest(r) => ("review", &r.prompt, &r.executor_config),
            ExecutorActionType::ScriptRequest(_) => return None,
        };
        if parse_slash_command::<SlashCommandCall<'_>>(prompt).is_some() {
            return None;
        }
        let pool = &self.db.pool;
        let session = Session::find_by_id(pool, process.session_id).await.ok()??;
        let ephemeral = Session::is_ephemeral(pool, session.id)
            .await
            .unwrap_or(false);
        let repos = WorkspaceRepo::find_repos_with_target_branch_for_workspace(pool, workspace.id)
            .await
            .unwrap_or_default();
        let vibe = VibeRun::find_by_workspace_id(pool, workspace.id)
            .await
            .ok()
            .flatten()
            .map(|run| PromptHookVibe {
                phase: run.phase,
                review_session_id: run.review_session_id,
            });
        let as_text = |value: serde_json::Value| value.as_str().map(str::to_string);
        let request = PromptHookRequest {
            host_id: prompt_hooks::host_id().to_string(),
            kind,
            prompt: prompt.clone(),
            executor: action
                .base_executor()
                .and_then(|e| serde_json::to_value(e).ok())
                .and_then(as_text),
            variant: config.variant.clone(),
            execution_id: process.id,
            run_reason: serde_json::to_value(&process.run_reason)
                .ok()
                .and_then(as_text)
                .unwrap_or_default(),
            workspace: PromptHookWorkspace {
                id: workspace.id,
                name: workspace.name.clone(),
                branch: workspace.branch.clone(),
                in_place: workspace.in_place,
                issue_id: workspace.task_id,
            },
            session: PromptHookSession {
                id: session.id,
                name: session.name.clone(),
                executor: session.executor.clone(),
                ephemeral,
            },
            repos: repos
                .into_iter()
                .map(|r| PromptHookRepo {
                    id: r.repo.id,
                    name: r.repo.name,
                    path: r.repo.path.to_string_lossy().into_owned(),
                    target_branch: r.target_branch,
                })
                .collect(),
            vibe,
        };
        let result = prompt_hooks::ask(&request).await?;
        let mut hooked = action.clone();
        match &mut hooked.typ {
            ExecutorActionType::CodingAgentInitialRequest(r) => r.prompt = result.apply(&r.prompt),
            ExecutorActionType::CodingAgentFollowUpRequest(r) => r.prompt = result.apply(&r.prompt),
            ExecutorActionType::ReviewRequest(r) => r.prompt = result.apply(&r.prompt),
            ExecutorActionType::ScriptRequest(_) => return None,
        }
        tracing::info!(
            execution_id = %process.id,
            "prompt hooks extended the turn's prompt"
        );
        Some(hooked)
    }

    /// Merge an approved run and report the outcome as a `vibe.merge_result`
    /// event. Runs when the worker asks for the merge, on a waiting merge's
    /// scheduled retry and on a manual retry; `retry` is the merge-retry
    /// budget already spent. A failure that may clear by itself (another
    /// checkout's edits, a git lock) is waited out here before it is reported.
    async fn vibe_attempt_merge(
        &self,
        workspace: &Workspace,
        vibe_run: &VibeRun,
        retry: u32,
    ) -> Result<(), ContainerError> {
        let pool = &self.db.pool;
        let workspace_id = workspace.id;
        let merging = VibePhase::Merging.as_str();
        // A run that confirmed its PR bases when its review began merges into
        // the targets it confirmed then, not whatever the workspace names now.
        let repos = if vibe_run.pr_bases.is_some() {
            let confirmed = async {
                let bases = services::services::vibe_pr_bases::validate(
                    pool, &self.git, workspace, vibe_run, false,
                )
                .await?;
                services::services::vibe_pr_bases::confirmed_merge_repos(
                    pool, &self.git, workspace, &bases,
                )
                .await
            }
            .await;
            match confirmed {
                Ok(repos) => repos,
                Err(reason) => {
                    if VibeRun::record_merge_failure(
                        pool,
                        workspace_id,
                        vibe_run.generation,
                        merging,
                        &reason,
                        None,
                    )
                    .await
                    .map_err(|e| ContainerError::Other(anyhow!(e)))?
                    {
                        self.vibe_report_merge(
                            workspace_id,
                            vibe_run,
                            serde_json::json!({ "outcome": "failed", "error": reason }),
                        )
                        .await;
                    }
                    return Ok(());
                }
            }
        } else {
            WorkspaceRepo::find_repos_with_target_branch_for_workspace(pool, workspace_id).await?
        };
        // Only a merge already in `merging` carries its wait on; an approve
        // from review or a re-approve after blocked starts a new one.
        let (wait_since, wait_attempts) = if vibe_run.phase == merging {
            (
                vibe_run.merge_wait_since,
                vibe_run.merge_wait_attempts as u32,
            )
        } else {
            (None, 0)
        };
        if !VibeRun::begin_merge(pool, vibe_run, retry.into())
            .await
            .map_err(|e| ContainerError::Other(anyhow!(e)))?
        {
            return Ok(());
        }
        if let Some(client) = &self.remote_client {
            self.vibe_tag(client, vibe_run.task_id, vibe_orchestrator::TAG_APPROVE)
                .await;
        }

        // Git refuses blocking local edits. Never ask an agent to settle
        // another checkout's WIP: wait for its owner first.
        let Some((outcome, detail, base_busy)) = self
            .vibe_perform_merge(workspace, &repos, vibe_run.generation)
            .await
        else {
            return Ok(());
        };
        if VibeRun::find_by_workspace_id(pool, workspace_id)
            .await
            .map_err(|e| ContainerError::Other(anyhow!(e)))?
            .is_none_or(|current| {
                current.generation != vibe_run.generation || current.phase != merging
            })
        {
            return Ok(());
        }
        let detail = cap_merge_error(&detail);
        let now = Utc::now();
        let failed = |outcome: &str| serde_json::json!({ "outcome": outcome, "error": detail });
        let report = match outcome {
            MergeOutcome::Success | MergeOutcome::SkippedOpenPr => {
                if !VibeRun::finish_merge(pool, workspace_id, vibe_run.generation)
                    .await
                    .map_err(|e| ContainerError::Other(anyhow!(e)))?
                {
                    return Ok(());
                }
                // Push the local merge status to the remote so cloud clients
                // reflect the merge — parity with the manual merge path
                // (workspaces/git.rs). Best-effort: handles auth/404 itself.
                if let Some(client) = &self.remote_client {
                    remote_sync::sync_local_workspace_merge_to_remote(client, workspace_id).await;
                }
                let merged = outcome == MergeOutcome::Success;
                tracing::info!(
                    "vibe: workspace {} {}",
                    workspace_id,
                    if merged {
                        "merged"
                    } else {
                        "skipped the merge for its open PR"
                    }
                );
                serde_json::json!({
                    "outcome": if merged { "merged" } else { "skipped_open_pr" },
                })
            }
            MergeOutcome::DirtyBase | MergeOutcome::Transient => {
                let waited = wait_since.map(|since| (now - since).to_std().unwrap_or_default());
                let state = MergeWaitState {
                    waited,
                    wait_attempts,
                    base_busy,
                };
                if let Some((attempt, delay)) = next_merge_wait(&state) {
                    let wait = MergeWait {
                        since: wait_since.unwrap_or(now),
                        attempts: attempt as i64,
                        retry_at: now + chrono::Duration::from_std(delay).unwrap_or_default(),
                    };
                    let _ = VibeRun::record_merge_failure(
                        pool,
                        workspace_id,
                        vibe_run.generation,
                        merging,
                        &detail,
                        Some(&wait),
                    )
                    .await;
                    tracing::info!(
                        "vibe: workspace {} merge waits (attempt {}, retry at {}): {}",
                        workspace_id,
                        attempt,
                        wait.retry_at,
                        detail
                    );
                    return Ok(());
                }
                let mut report = failed("wait_expired");
                report["waited_minutes"] = (waited.unwrap_or_default().as_secs() / 60).into();
                report
            }
            MergeOutcome::Conflict => failed("conflict"),
            MergeOutcome::OtherFailure => failed("failed"),
        };
        if report["outcome"] != "merged" && report["outcome"] != "skipped_open_pr" {
            tracing::warn!(
                "vibe: workspace {} merge failed ({}): {}",
                workspace_id,
                report["outcome"],
                detail
            );
            if !VibeRun::record_merge_failure(
                pool,
                workspace_id,
                vibe_run.generation,
                merging,
                &detail,
                None,
            )
            .await
            .map_err(|e| ContainerError::Other(anyhow!(e)))?
            {
                return Ok(());
            }
        }
        self.vibe_report_merge(workspace_id, vibe_run, report).await;
        Ok(())
    }

    async fn vibe_report_merge(
        &self,
        workspace_id: Uuid,
        vibe_run: &VibeRun,
        report: serde_json::Value,
    ) {
        if let Err(e) = emit_event(
            &self.db.pool,
            workspace_id,
            vibe_run.generation,
            EVENT_MERGE_RESULT,
            vibe_run.review_session_id,
            None,
            report,
        )
        .await
        {
            tracing::error!(
                "vibe: reporting the merge of {} failed: {}",
                workspace_id,
                e
            );
        }
    }

    /// Stop the run for a person. A run the follow-up blocked keeps the step
    /// a retry resumes in; a failed merge also leaves its reason on the issue
    /// and hands the issue to a human (In review).
    async fn vibe_block(&self, workspace: &Workspace, run: &VibeRun, reason: &str) {
        let pool = &self.db.pool;
        let workspace_id = workspace.id;
        if run.phase != VibePhase::Blocked.as_str() {
            let _ = VibeRun::set_phase(pool, workspace_id, VibePhase::Blocked.as_str()).await;
        }
        let merge_failure = run
            .last_error
            .as_deref()
            .filter(|_| run.failed_phase.is_none() && run.phase != VibePhase::Done.as_str());
        if let Some(client) = &self.remote_client {
            self.vibe_tag(client, run.task_id, vibe_orchestrator::TAG_BLOCK)
                .await;
            if let Some(detail) = merge_failure {
                self.vibe_comment(
                    client,
                    run.task_id,
                    &vibe_orchestrator::merge_blocked_comment(detail, run.review_session_id),
                )
                .await;
                if let Err(e) = client.mark_workspace_issue_for_review(workspace_id).await {
                    tracing::warn!("vibe: mark_for_review failed for {}: {}", workspace_id, e);
                }
            }
        }
        tracing::warn!("vibe: workspace {} blocked: {}", workspace_id, reason);
        // Archived is put away by someone already: the tag says it, nobody is
        // to be called back to it.
        if workspace.archived {
            return;
        }
        let source_key = format!(
            "vibe-blocked:{workspace_id}:{}",
            run.updated_at.timestamp_micros()
        );
        if let Some(detail) = merge_failure {
            self.vibe_notify_merge_failed(workspace, detail, source_key)
                .await;
            return;
        }
        let title = match run.failed_phase.as_deref() {
            Some("pushing") => "Target push failed",
            Some("creating_pr") => "PR creation failed",
            _ => "Vibe run blocked",
        };
        self.vibe_notify_raw(workspace, title, reason, source_key, false)
            .await;
    }

    /// The run reached its end: its issue goes to In review and the user is
    /// told it is ready.
    async fn vibe_finish(&self, workspace: &Workspace, run: &VibeRun) {
        if let Some(client) = &self.remote_client
            && let Err(e) = client.mark_workspace_issue_for_review(workspace.id).await
        {
            tracing::warn!("vibe: mark_for_review failed for {}: {}", workspace.id, e);
        }
        tracing::info!("vibe: workspace {} → In review", workspace.id);
        self.vibe_notify_ready_for_review(
            workspace,
            format!(
                "review-ready:{}:{}",
                workspace.id,
                run.updated_at.timestamp_micros()
            ),
        )
        .await;
    }

    /// Automatic workflow events use the same central routing as task completion.
    async fn vibe_notify_ready_for_review(&self, workspace: &Workspace, source_key: String) {
        let name = workspace.name.as_deref().unwrap_or(&workspace.branch);
        self.notification_service
            .notify_raw(
                "Ready for review",
                &format!("'{name}' is ready for review"),
                workspace.id,
                source_key,
                true,
            )
            .await;
    }

    /// Raw workflow alert saying the auto-merge gave up and why. The issue still
    /// moves to "In review" for a human, but reusing the "ready for review"
    /// notice here hid the failure (e.g. a dirty base checkout) entirely.
    async fn vibe_notify_merge_failed(
        &self,
        workspace: &Workspace,
        detail: &str,
        source_key: String,
    ) {
        // The issue comment tells the user's other devices.
        self.vibe_notify_raw(workspace, "Auto-merge failed", detail, source_key, true)
            .await;
    }

    async fn vibe_notify_raw(
        &self,
        workspace: &Workspace,
        title: &str,
        detail: &str,
        source_key: String,
        local_only: bool,
    ) {
        let name = workspace.name.as_deref().unwrap_or(&workspace.branch);
        // Git stderr dumps are multi-line and long; flatten and cap for a push body.
        let mut detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        if detail.is_empty() {
            detail = "see server log".to_string();
        } else if detail.chars().count() > 300 {
            detail = format!("{}…", detail.chars().take(300).collect::<String>());
        }
        self.notification_service
            .notify_raw(
                title,
                &format!("'{name}': {detail}"),
                workspace.id,
                source_key,
                local_only,
            )
            .await;
    }

    /// Best-effort attach of a `vibe-*` tag (for human visibility only).
    async fn vibe_tag(&self, client: &RemoteClient, issue_id: Uuid, name: &str) {
        if let Err(e) = vibe_tags::add_issue_tag_by_name(client, issue_id, name).await {
            tracing::warn!(
                "vibe: failed to add tag '{}' to issue {}: {}",
                name,
                issue_id,
                e
            );
        }
    }

    /// Best-effort issue comment (the auto-merge failure reason).
    async fn vibe_comment(&self, client: &RemoteClient, issue_id: Uuid, message: &str) {
        let request = api_types::CreateIssueCommentRequest {
            id: None,
            issue_id,
            message: message.to_string(),
            parent_id: None,
            github_comment_id: None,
            github_author_login: None,
        };
        if let Err(e) = client.create_issue_comment(&request).await {
            tracing::warn!("vibe: failed to comment on issue {}: {}", issue_id, e);
        }
    }

    /// Collect a failed cleanup script's stdout/stderr (tail-capped) for pasting
    /// into the fix prompt.
    async fn vibe_cleanup_failure_log(&self, exec_id: Uuid) -> String {
        // Logs stream to files (and the in-memory MsgStore), NOT the
        // execution_process_logs DB table, so a DB read returns nothing right
        // after completion — which made this always paste "(로그가 비어 있음)".
        // Prefer the still-alive MsgStore, mirroring the rate-limit detection
        // path above; once it is gone (a cleanup that failed to start), read
        // the log file its start failure was written to.
        let msgs = if let Some(store) = self.get_msg_store_by_id(&exec_id).await {
            store.get_history()
        } else {
            services::services::execution_process::load_raw_log_messages(&self.db.pool, exec_id)
                .await
                .unwrap_or_default()
        };
        vibe_orchestrator::cleanup_failure_log_text(&msgs, 4000)
    }

    /// Reuse the user's complete executor config for backend-driven turns,
    /// including sandbox and permission policies. Unset overrides must stay
    /// unset so the selected profile remains authoritative.
    async fn vibe_executor_config(&self, session_id: Uuid) -> Option<ExecutorConfig> {
        ExecutionProcess::latest_executor_config_for_session(&self.db.pool, session_id)
            .await
            .ok()
            .flatten()
    }

    /// Send a backend-driven follow-up prompt into `ctx.session` (continue,
    /// cleanup-fix, review B, conflict-resolve), chaining cleanup as usual.
    async fn vibe_send_followup(
        &self,
        workspace: &Workspace,
        session: &Session,
        prompt: &str,
    ) -> Result<(), ContainerError> {
        // No profile means we cannot spawn anything; surface it as an error so
        // the step fails, its event goes back counted, and the worker blocks
        // the run once the step keeps failing.
        let Some(executor_config) = self.vibe_executor_config(session.id).await else {
            return Err(ContainerError::Other(anyhow!(
                "vibe: no executor profile for session {}, cannot send follow-up",
                session.id
            )));
        };
        let repos = WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;
        let cleanup_action = self.cleanup_actions_for_repos(&repos);
        // Never resumes another agent's native session (see `coding_turn_request`).
        let action_type =
            coding_turn_request(&self.db.pool, session, prompt, &executor_config, false).await?;
        let action = ExecutorAction::new(action_type, cleanup_action.map(Box::new));
        self.start_execution(
            workspace,
            session,
            &action,
            &ExecutionProcessRunReason::CodingAgent,
        )
        .await?;
        Ok(())
    }

    /// `start-review`: open a fresh review session in the same workspace and
    /// send the review prompt. Records the review session on the run only after the
    /// execution actually starts, so a spawn failure doesn't strand the run in
    /// the `review` phase pointing at a session that never ran.
    async fn vibe_start_review_session(
        &self,
        workspace: &Workspace,
        session: &Session,
        prompt: &str,
        executor_config: Option<ExecutorConfig>,
    ) -> Result<Session, ContainerError> {
        let (review_session, executor_config) = self
            .vibe_create_review_session(workspace, session, executor_config)
            .await?;
        if let Err(e) = self
            .vibe_spawn_review_agent(workspace, &review_session, prompt, executor_config)
            .await
        {
            // The step is tried again: leave no empty review session per try.
            let _ = Session::delete(&self.db.pool, review_session.id).await;
            return Err(e);
        }

        // Record the review session only AFTER the execution actually started:
        // a spawn failure returns before any phase change, so the run stays in
        // `coding` and the worker's `start-review` is tried again — instead of
        // the run being stranded in `review` pointing at a session that never
        // ran.
        VibeRun::begin_review(&self.db.pool, workspace.id, review_session.id, None)
            .await
            .map_err(|e| ContainerError::Other(anyhow!("vibe begin_review failed: {e}")))?;
        Ok(review_session)
    }

    /// First half of [`Self::vibe_start_review_session`]: resolve the executor
    /// config and create the (empty) review session.
    async fn vibe_create_review_session(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_config: Option<ExecutorConfig>,
    ) -> Result<(Session, ExecutorConfig), ContainerError> {
        // See `vibe_send_followup`: a missing profile must error, not no-op, so
        // the run is not silently abandoned in a non-terminal phase. A manual
        // review uses the chat selector config; automated reviews inherit the
        // source session's executor config.
        let executor_config = match executor_config {
            Some(executor_config) => executor_config,
            None => self.vibe_executor_config(session.id).await.ok_or_else(|| {
                ContainerError::Other(anyhow!(
                    "vibe: no executor profile for session {}, cannot start review",
                    session.id
                ))
            })?,
        };

        let session_id = Uuid::new_v4();
        let create = CreateSession {
            executor: Some(executor_config.executor.to_string()),
            variant: executor_config.variant.clone(),
            name: Some("vibe-review".to_string()),
        };
        let review_session =
            Session::create(&self.db.pool, &create, session_id, workspace.id).await?;
        Ok((review_session, executor_config))
    }

    /// Second half of [`Self::vibe_start_review_session`]: spawn the review
    /// agent. Moving the run to the review phase is up to the caller.
    async fn vibe_spawn_review_agent(
        &self,
        workspace: &Workspace,
        review_session: &Session,
        prompt: &str,
        executor_config: ExecutorConfig,
    ) -> Result<(), ContainerError> {
        let working_dir = review_session
            .agent_working_dir
            .as_ref()
            .filter(|dir| !dir.is_empty())
            .cloned();
        let repos = WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;
        let cleanup_action = self.cleanup_actions_for_repos(&repos);
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: prompt.to_string(),
                executor_config,
                working_dir,
                handoff_from: None,
                handoff_session_id: None,
                handoff_user_prompt: None,
            }),
            cleanup_action.map(Box::new),
        );
        self.start_execution(
            workspace,
            review_session,
            &action,
            &ExecutionProcessRunReason::CodingAgent,
        )
        .await?;
        Ok(())
    }

    /// Fast-forward merge each qualifying repo into its target branch,
    /// classifying the outcome for [`Self::vibe_attempt_merge`]. Remote-only targets
    /// are first materialized as local tracking branches, matching manual Merge.
    /// Skips repos with an open PR or an already-recorded direct merge.
    /// Returns the outcome, a short human-readable detail of what went wrong
    /// (empty on success) for the run's `last_error`, the issue comment and
    /// the notification — the outcome alone hid *why* an auto-merge gave up —
    /// and whether a session is running in a checkout whose edits block it.
    /// `None` means a newer review or retry superseded this attempt.
    async fn vibe_perform_merge(
        &self,
        workspace: &Workspace,
        workspace_repos: &[RepoWithTargetBranch],
        generation: i64,
    ) -> Option<(MergeOutcome, String, bool)> {
        let workspace_id = workspace.id;
        let failed = |message: String| {
            let outcome = if vibe_orchestrator::is_transient_git_error(&message) {
                MergeOutcome::Transient
            } else {
                MergeOutcome::OtherFailure
            };
            Some((outcome, message, false))
        };

        if workspace_repos.is_empty() {
            return failed("workspace has no repos to merge".to_string());
        }

        let container_ref = match self.ensure_container_exists(workspace).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("vibe merge: ensure container failed: {}", e);
                return failed(format!("ensure container failed: {e}"));
            }
        };
        let workspace_path = Path::new(&container_ref);

        let mut any_conflict = false;
        let mut any_dirty_base = false;
        let mut base_busy = false;
        let mut failures = MergeFailures::default();
        // Whether at least one repo reached a review-ready state: freshly merged,
        // already merged, or carrying an open PR. Without this, a run where every
        // repo is skipped would fall through to `Success` and mark the issue In
        // review / Done even though nothing actually merged.
        let mut any_review_ready = false;
        // Whether one of them is merged, not just skipped for its open PR.
        let mut any_merged = false;

        for workspace_repo in workspace_repos {
            let repo = &workspace_repo.repo;
            // Held through rebase, merge and its record: a concurrent approve
            // into the same checkout waits here, then rebases onto our merge.
            let _checkout = lock_repo_checkout(&repo.path).await;
            let _generation = VibeRun::lock_generation(workspace_id).await;
            match VibeRun::find_by_workspace_id(&self.db.pool, workspace_id).await {
                Ok(Some(run))
                    if run.generation == generation && run.phase == VibePhase::Merging.as_str() => {
                }
                Ok(_) => return None,
                Err(e) => return failed(format!("load vibe run failed: {e}")),
            }

            let merges =
                match Merge::find_by_workspace_and_repo_id(&self.db.pool, workspace_id, repo.id)
                    .await
                {
                    Ok(merges) => merges,
                    Err(e) => {
                        failures.other(format!("{}: load merges failed: {e}", repo.name));
                        continue;
                    }
                };
            if merges.iter().any(
                |m| matches!(m, Merge::Pr(pr) if matches!(pr.pr_info.status, MergeStatus::Open)),
            ) {
                // Open PR is the review artifact → legitimately In review.
                any_review_ready = true;
                continue;
            }
            // Idempotency: a direct merge was already recorded for this
            // workspace — but that alone does NOT mean the branch is fully
            // merged *now*. If the workspace was merged once and then gained
            // more commits (e.g. a manual merge, more work, then a review →
            // approve), those new commits are still unmerged and must land.
            // Only skip when the branch has not advanced past its target
            // (`ahead == 0`); otherwise fall through to the merge below.
            // Skipping unconditionally stranded post-merge commits, leaving an
            // approved review marked "merged → In review" without merging them.
            if merges.iter().any(|m| matches!(m, Merge::Direct(_))) {
                match self.git.get_branch_status(
                    &repo.path,
                    &workspace.branch,
                    &workspace_repo.target_branch,
                ) {
                    // No commits ahead of target → everything already merged.
                    Ok((0, _)) => {
                        any_review_ready = true;
                        any_merged = true;
                        continue;
                    }
                    // Commits added since the recorded merge → merge them below.
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(
                            "vibe merge: branch status failed for {}: {}",
                            repo.name,
                            e
                        );
                        failures.other(format!("{}: branch status failed: {e}", repo.name));
                        continue;
                    }
                }
            }

            let is_target_remote = match self
                .git
                .is_remote_branch(&repo.path, &workspace_repo.target_branch)
            {
                Ok(is_remote) => is_remote,
                Err(e) => {
                    tracing::error!(
                        "vibe merge: is_remote_branch failed for {}: {}",
                        repo.name,
                        e
                    );
                    failures.other(format!("{}: is_remote_branch failed: {e}", repo.name));
                    continue;
                }
            };
            // Match the manual Merge action: a remote-only target such as
            // `origin/feature` is materialized as a local tracking branch
            // (`feature`) before merging. Persist the local target only after
            // the merge succeeds, so a failed attempt does not silently rewrite
            // the workspace configuration.
            let target_branch = if is_target_remote {
                match self
                    .git
                    .ensure_local_branch_for_remote(&repo.path, &workspace_repo.target_branch)
                {
                    Ok(branch) => branch,
                    Err(e) => {
                        tracing::error!(
                            "vibe merge: materialize remote target failed for {}: {}",
                            repo.name,
                            e
                        );
                        failures.other(format!(
                            "{}: materialize remote target failed: {e}",
                            repo.name
                        ));
                        continue;
                    }
                }
            } else {
                workspace_repo.target_branch.clone()
            };

            let worktree_path = workspace_path.join(&repo.name);
            let mut merge_result = self.git.merge_changes(
                &repo.path,
                &worktree_path,
                &workspace.branch,
                &target_branch,
            );

            // The base moved forward since the workspace branched, so a
            // fast-forward merge is impossible. Rather than immediately handing
            // this to the agent as a "conflict", try an automatic rebase onto
            // the latest target first — most diverged bases rebase cleanly.
            // Only a rebase that itself reports conflicts is a real conflict the
            // agent must resolve; the error type (MergeConflicts) routes it to
            // the conflict-resolution turn via the classifier below.
            if matches!(merge_result, Err(GitServiceError::BranchesDiverged(_))) {
                tracing::info!(
                    "vibe merge: base diverged for {}, attempting auto-rebase",
                    repo.name
                );
                match self.git.rebase_branch(
                    &repo.path,
                    &worktree_path,
                    &target_branch,
                    &target_branch,
                    &workspace.branch,
                ) {
                    Ok(_) => {
                        // Rebase landed cleanly — the workspace branch is now
                        // strictly ahead of target, so re-attempt the merge.
                        tracing::info!(
                            "vibe merge: auto-rebase succeeded for {}, retrying merge",
                            repo.name
                        );
                        merge_result = self.git.merge_changes(
                            &repo.path,
                            &worktree_path,
                            &workspace.branch,
                            &target_branch,
                        );
                    }
                    // Rebase failed. A conflict becomes the agent's job; any
                    // other error is an other-failure. Both are classified by
                    // matching on the error type in the block below.
                    Err(e) => {
                        merge_result = Err(e);
                    }
                }
            }

            match merge_result {
                Ok(merge_commit_id) => {
                    if is_target_remote
                        && let Err(e) = WorkspaceRepo::update_target_branch_if_unchanged(
                            &self.db.pool,
                            workspace_id,
                            repo.id,
                            &workspace_repo.target_branch,
                            &target_branch,
                        )
                        .await
                    {
                        tracing::error!(
                            "vibe merge: persist materialized target failed for {}: {}",
                            repo.name,
                            e
                        );
                        failures.other(format!(
                            "{}: persist materialized target failed: {e}",
                            repo.name
                        ));
                        continue;
                    }
                    if let Err(e) = Merge::create_direct(
                        &self.db.pool,
                        workspace_id,
                        repo.id,
                        &target_branch,
                        &merge_commit_id,
                    )
                    .await
                    {
                        tracing::error!("vibe merge: record merge failed for {}: {}", repo.name, e);
                        failures.other(format!("{}: record merge failed: {e}", repo.name));
                    } else {
                        any_review_ready = true;
                        any_merged = true;
                    }
                }
                Err(GitServiceError::MergeConflicts { .. })
                | Err(GitServiceError::BranchesDiverged(_)) => {
                    tracing::warn!("vibe merge: conflict merging {}", repo.name);
                    failures
                        .messages
                        .push(format!("{}: merge conflict", repo.name));
                    any_conflict = true;
                }
                Err(GitServiceError::WorktreeDirty(branch, files)) if branch == target_branch => {
                    let (holders, busy) =
                        self.vibe_dirty_checkout_holders(&repo.path, &branch).await;
                    tracing::warn!(
                        "vibe merge: '{}' checkout has uncommitted changes blocking {}: {}{}",
                        branch,
                        repo.name,
                        files,
                        holders
                    );
                    failures.messages.push(format!(
                        "{}: '{branch}' checkout has uncommitted changes: {files}{holders}",
                        repo.name
                    ));
                    any_dirty_base = true;
                    base_busy |= busy;
                }
                Err(e) => {
                    tracing::warn!("vibe merge: merge_changes failed for {}: {}", repo.name, e);
                    failures.other(format!("{}: {e}", repo.name));
                }
            }
        }

        // A conflict is the agent's to resolve; a lasting failure in any repo
        // escalates; only then is waiting worth it.
        let outcome = if any_conflict {
            MergeOutcome::Conflict
        } else if failures.lasting {
            MergeOutcome::OtherFailure
        } else if any_dirty_base {
            MergeOutcome::DirtyBase
        } else if failures.transient {
            MergeOutcome::Transient
        } else if any_merged {
            MergeOutcome::Success
        } else if any_review_ready {
            MergeOutcome::SkippedOpenPr
        } else {
            // Nothing merged and no review artifact. Escalate to a human instead
            // of silently marking the issue as merged.
            failures
                .messages
                .push("nothing merged and no open PR".to_string());
            MergeOutcome::OtherFailure
        };
        Some((outcome, failures.messages.join("; "), base_busy))
    }

    /// Where the dirty `branch` checkout of `repo_path` is and which in-place
    /// sessions work in it (running ones first), appended to the merge failure
    /// so a human or the review session can tell whose edits they likely are.
    /// `true` when one of them is running.
    async fn vibe_dirty_checkout_holders(&self, repo_path: &Path, branch: &str) -> (String, bool) {
        const MAX_SHOWN: usize = 5;
        let Ok(Some((checkout, _))) = self.git.dirty_checkout_of_branch(repo_path, branch) else {
            return (String::new(), false);
        };
        let checkout = std::fs::canonicalize(&checkout).unwrap_or(checkout);
        // In-place sessions run in the checkout itself (or a folder above it).
        let mut holders: Vec<_> = Workspace::in_place_sessions(&self.db.pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|holder| {
                let folder = PathBuf::from(&holder.folder);
                checkout.starts_with(std::fs::canonicalize(&folder).unwrap_or(folder))
            })
            .collect();
        holders.sort_by_key(|holder| !holder.running);
        let busy = holders.first().is_some_and(|holder| holder.running);
        let shown: Vec<String> = holders
            .iter()
            .take(MAX_SHOWN)
            .map(|holder| {
                let running = if holder.running { " (running)" } else { "" };
                format!("'{}' session {}{running}", holder.name, holder.session_id)
            })
            .collect();
        let holders = if shown.is_empty() {
            "no in-place session works there".to_string()
        } else {
            format!("in-place sessions there: {}", shown.join(", "))
        };
        (
            format!(" (checkout {}; {holders})", checkout.display()),
            busy,
        )
    }
}

/// A merge attempt's failure messages, split by whether waiting may clear them.
#[derive(Default)]
struct MergeFailures {
    messages: Vec<String>,
    transient: bool,
    lasting: bool,
}

impl MergeFailures {
    /// A failure other than a conflict or a dirty base: transient (a lock, the
    /// network) or lasting, by its message.
    fn other(&mut self, message: String) {
        if vibe_orchestrator::is_transient_git_error(&message) {
            self.transient = true;
        } else {
            self.lasting = true;
        }
        self.messages.push(message);
    }
}

/// Appended to the commit reminder so an agent whose rules forbid committing
/// its evidence or logs moves them out of the repository instead.
fn scratch_commit_hint(scratch_dir: &Path) -> String {
    format!(
        "\nFiles that must not be committed (evidence, logs, intermediate data, one-off scripts) \
         belong in {}, which git never tracks: move them there instead of committing them.",
        scratch_dir.display()
    )
}

/// Git's merge errors can list many files; keep `last_error`, the comment and
/// the journal event small.
fn cap_merge_error(detail: &str) -> String {
    const MAX_CHARS: usize = 2000;
    if detail.chars().count() <= MAX_CHARS {
        detail.to_string()
    } else {
        format!("{}…", detail.chars().take(MAX_CHARS).collect::<String>())
    }
}

fn failure_exit_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatusExt::from_raw(256) // Exit code 1 (shifted by 8 bits)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(1)
    }
}

#[derive(Debug)]
struct ExecutionModelStore {
    db: DBService,
    execution_id: Uuid,
}

#[async_trait]
impl SessionModelStore for ExecutionModelStore {
    async fn save(&self, model: Option<&str>, tier: Option<&str>) -> std::io::Result<()> {
        ExecutionProcess::save_model_selection(&self.db.pool, self.execution_id, model, tier)
            .await
            .map_err(std::io::Error::other)
    }
}

#[async_trait]
impl ContainerService for LocalContainerService {
    #[cfg(test)]
    async fn select_autopilot_executor(
        &self,
        session_id: Uuid,
        current: ExecutorConfig,
    ) -> anyhow::Result<ExecutorConfig> {
        let probe = tests::AUTOPILOT_PROBES
            .lock()
            .unwrap()
            .get(&session_id)
            .cloned();
        if let Some(probe) = probe {
            let (result, reply) = tokio::sync::oneshot::channel();
            probe
                .send((current, result))
                .map_err(|_| anyhow::anyhow!("test probe closed"))?;
            return reply.await?;
        }
        services::services::autopilot::resolve_executor(session_id, current).await
    }

    async fn resume_deferred_finalization(&self, session_id: Uuid) -> Result<(), ContainerError> {
        LocalContainerService::resume_deferred_finalization(self, session_id).await
    }

    fn msg_stores(&self) -> &Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>> {
        &self.msg_stores
    }

    fn container_locks(&self) -> &ContainerLocks {
        &self.container_locks
    }

    fn session_start_locks(&self) -> &ContainerLocks {
        &self.session_start_locks
    }

    fn session_stop_signals(&self) -> &SessionStopSignals {
        &self.session_stop_signals
    }

    async fn has_live_child(&self, execution_process_id: Uuid) -> bool {
        self.child_store
            .read()
            .await
            .contains_key(&execution_process_id)
    }

    async fn subagent_handle(&self, id: &Uuid) -> Option<SubagentLiveHandle> {
        let map = self.subagent_handles.read().await;
        map.get(id).cloned()
    }

    fn db(&self) -> &DBService {
        &self.db
    }

    fn events(&self) -> &EventService {
        &self.events
    }

    fn git(&self) -> &GitService {
        &self.git
    }

    fn notification_service(&self) -> &NotificationService {
        &self.notification_service
    }

    fn queued_message_service(&self) -> &QueuedMessageService {
        &self.queued_message_service
    }

    async fn wait_for_session_ready(&self, session_id: Uuid) {
        if tokio::time::timeout(
            SESSION_READY_WAIT_TIMEOUT,
            self.session_finalization.wait_until_ready(session_id),
        )
        .await
        .is_err()
        {
            tracing::warn!(
                session_id = %session_id,
                "Timed out waiting for session finalization; proceeding with possibly stale metadata"
            );
        }
    }

    async fn touch(&self, workspace: &Workspace) -> Result<(), ContainerError> {
        let now = Instant::now();

        // We debounce touches to avoid excessive database writes, which in SQLites causes DB locks
        let should_debounce = |last_touch: &Instant| -> bool {
            now.duration_since(*last_touch) < WORKSPACE_TOUCH_DEBOUNCE
        };

        // Quick check with read lock
        if self
            .workspace_touch_times
            .read()
            .await
            .get(&workspace.id)
            .is_some_and(should_debounce)
        {
            return Ok(());
        }

        let mut map = self.workspace_touch_times.write().await;
        // Clean up stale entries older than the debounce window, reduce memory usage over time
        map.retain(|_, time| should_debounce(time));
        // check in case another thread has touched already
        if map.get(&workspace.id).is_some_and(should_debounce) {
            return Ok(());
        }
        map.insert(workspace.id, now);
        drop(map);

        Workspace::touch(&self.db.pool, workspace.id).await?;
        Ok(())
    }

    async fn store_db_stream_handle(&self, id: Uuid, handle: JoinHandle<()>) {
        self.add_db_stream_handle(id, handle).await;
    }

    async fn take_db_stream_handle(&self, id: &Uuid) -> Option<JoinHandle<()>> {
        LocalContainerService::take_db_stream_handle(self, id).await
    }

    async fn store_normalizer_handles(&self, id: Uuid, handles: Vec<JoinHandle<()>>) {
        self.normalizer_handles.write().await.insert(id, handles);
    }

    async fn take_normalizer_handles(&self, id: &Uuid) -> Vec<JoinHandle<()>> {
        self.normalizer_handles
            .write()
            .await
            .remove(id)
            .unwrap_or_default()
    }

    async fn mark_output_pipeline_ready(&self, id: Uuid) {
        self.output_pipeline.mark_ready(id).await;
    }

    async fn finalize_cancelled_rate_limit_resume(
        &self,
        execution_process_id: Uuid,
    ) -> Result<(), ContainerError> {
        let ctx = ExecutionProcess::load_context(&self.db.pool, execution_process_id).await?;

        if ExecutionProcess::has_running_non_dev_server_processes_for_session(
            &self.db.pool,
            ctx.session.id,
        )
        .await?
        {
            tracing::info!(
                "Skipping cancelled rate-limit finalization for execution {} because session {} has a running process",
                execution_process_id,
                ctx.session.id
            );
            return Ok(());
        }

        let drain_hold = self.queued_message_service.hold_drain(ctx.session.id);
        let finalized = self
            .handle_execution_post_completion(&ctx, ctx.execution_process.exit_code)
            .await;
        drop(drain_hold);
        self.resume_deferred_finalization(ctx.session.id).await?;
        if let Err(e) = self.drain_queue_if_idle(&ctx.session, &ctx.workspace).await {
            tracing::error!("Failed to start queued follow-up: {}", e);
        }
        finalized
    }

    async fn git_branch_prefix(&self) -> String {
        self.config.read().await.git_branch_prefix.clone()
    }

    fn workspace_to_current_dir(&self, workspace: &Workspace) -> PathBuf {
        PathBuf::from(workspace.container_ref.clone().unwrap_or_default())
    }

    async fn create(&self, workspace: &Workspace) -> Result<ContainerRef, ContainerError> {
        if workspace.in_place {
            // In-place ("quick chat") workspaces never materialize a worktree;
            // `container_ref` already points at the user's existing checkout.
            return Ok(workspace.container_ref.clone().unwrap_or_default());
        }
        let label = workspace.name.as_deref().unwrap_or("workspace");
        let workspace_dir_name =
            LocalContainerService::dir_name_from_workspace(&workspace.id, label);
        let workspace_dir = WorkspaceManager::get_workspace_base_dir().join(&workspace_dir_name);

        let (repositories, workspace_inputs) = self.workspace_repo_inputs(workspace.id).await?;

        let created_workspace = WorkspaceManager::create_workspace(
            &workspace_dir,
            &workspace_inputs,
            &workspace.branch,
        )
        .await
        .map_err(Self::map_workspace_manager_error)?;

        // Worktrees now exist on disk but `container_ref` is not yet persisted.
        // If the post-worktree steps fail here, the normal deletion path (which
        // reads `container_ref` from the DB) can't find this directory, leaving
        // an orphaned worktree. Clean it up directly on failure to close that
        // window (matters especially for ephemeral spec-intake workspaces).
        let post_worktree: Result<(), ContainerError> = async {
            // Copy project files and images to workspace
            self.copy_files_and_images(&created_workspace.workspace_dir, workspace)
                .await?;
            Self::create_workspace_config_files(&created_workspace.workspace_dir, &repositories)
                .await?;
            Ok(())
        }
        .await;

        if let Err(e) = post_worktree {
            tracing::error!(
                "Workspace {} setup failed after worktree creation; cleaning up {}: {}",
                workspace.id,
                created_workspace.workspace_dir.display(),
                e
            );
            if let Err(cleanup_err) =
                WorkspaceManager::cleanup_workspace(&created_workspace.workspace_dir, &repositories)
                    .await
            {
                tracing::warn!(
                    "Failed to clean up partially-created workspace {}: {}",
                    workspace.id,
                    cleanup_err
                );
            }
            return Err(e);
        }

        Workspace::update_container_ref(
            &self.db.pool,
            workspace.id,
            &created_workspace.workspace_dir.to_string_lossy(),
        )
        .await?;

        Ok(created_workspace
            .workspace_dir
            .to_string_lossy()
            .to_string())
    }

    async fn delete(&self, workspace: &Workspace) -> Result<(), ContainerError> {
        self.try_stop(workspace, true, None).await?;
        self.cleanup_workspace(workspace, false).await
    }

    async fn ensure_container_exists_unlocked(
        &self,
        workspace: &Workspace,
    ) -> Result<ContainerRef, ContainerError> {
        self.touch(workspace).await?;
        let (repositories, workspace_inputs) = self.workspace_repo_inputs(workspace.id).await?;

        let workspace_dir = if let Some(container_ref) = &workspace.container_ref {
            PathBuf::from(container_ref)
        } else {
            let label = workspace.name.as_deref().unwrap_or("workspace");
            let workspace_dir_name =
                LocalContainerService::dir_name_from_workspace(&workspace.id, label);
            WorkspaceManager::get_workspace_base_dir().join(&workspace_dir_name)
        };

        // In-place ("quick chat"): the agent runs directly in the user's existing
        // checkout. There is no worktree to materialize, and we must NOT copy
        // project files or write CLAUDE.md/AGENTS.md config shims — that would
        // mutate the real repo. `container_ref` is already set, so just return it.
        // Attachments are the exception: they go to the self-ignoring
        // `.vibe-attachments/` dir, so the agent can actually open the files the
        // user attached to the prompt.
        if workspace.in_place {
            self.copy_workspace_attachments(&workspace_dir, workspace)
                .await?;
            return Ok(workspace_dir.to_string_lossy().to_string());
        }

        WorkspaceManager::ensure_workspace_exists(
            &workspace_dir,
            &workspace_inputs,
            &workspace.branch,
        )
        .await
        .map_err(Self::map_workspace_manager_error)?;

        if workspace.container_ref.is_none() {
            Workspace::update_container_ref(
                &self.db.pool,
                workspace.id,
                &workspace_dir.to_string_lossy(),
            )
            .await?;
        }

        if workspace.worktree_deleted {
            Workspace::clear_worktree_deleted(&self.db.pool, workspace.id).await?;
        }

        // Copy project files and images (fast no-op if already exist)
        self.copy_files_and_images(&workspace_dir, workspace)
            .await?;

        Self::create_workspace_config_files(&workspace_dir, &repositories).await?;

        Ok(workspace_dir.to_string_lossy().to_string())
    }

    async fn is_container_clean(&self, workspace: &Workspace) -> Result<bool, ContainerError> {
        let Some(container_ref) = &workspace.container_ref else {
            return Ok(true);
        };

        let workspace_dir = PathBuf::from(container_ref);
        if !workspace_dir.exists() {
            return Ok(true);
        }

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;

        for repo in &repositories {
            let worktree_path = workspace_dir.join(&repo.name);
            if worktree_path.exists() {
                let (uncommitted, untracked) =
                    self.git().get_worktree_change_counts(&worktree_path)?;
                if uncommitted > 0 || untracked > 0 {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    async fn start_execution_inner(
        &self,
        workspace: &Workspace,
        execution_process: &ExecutionProcess,
        executor_action: &ExecutorAction,
    ) -> Result<(), ContainerError> {
        // Get the worktree path
        let container_ref = workspace
            .container_ref
            .as_ref()
            .ok_or(ContainerError::Other(anyhow!(
                "Container ref not found for workspace"
            )))?;
        let current_dir = PathBuf::from(container_ref);
        let hooked = self
            .apply_prompt_hooks(workspace, execution_process, executor_action)
            .await;
        let executor_action = hooked.as_ref().unwrap_or(executor_action);

        let approvals_service: Arc<dyn ExecutorApprovalService> =
            match executor_action.base_executor() {
                Some(
                    BaseCodingAgent::Codex
                    | BaseCodingAgent::ClaudeCode
                    | BaseCodingAgent::Gemini
                    | BaseCodingAgent::QwenCode
                    | BaseCodingAgent::Opencode
                    | BaseCodingAgent::OpencodeV2
                    | BaseCodingAgent::Pi
                    | BaseCodingAgent::ZCode
                    | BaseCodingAgent::Antigravity,
                ) => ExecutorApprovalBridge::new(
                    self.approvals.clone(),
                    self.db.clone(),
                    self.notification_service.clone(),
                    execution_process.id,
                ),
                _ => Arc::new(NoopExecutorApprovalService {}),
            };

        let repos = WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;
        let repo_names: Vec<String> = repos.iter().map(|r| r.name.clone()).collect();
        let repo_context = RepoContext::new(current_dir.clone(), repo_names);

        let commit_reminder_enabled = self
            .commit_reminder_enabled_for(workspace, execution_process.session_id)
            .await;
        let config = self.config.read().await;
        let mut commit_reminder_prompt = config
            .commit_reminder_prompt
            .clone()
            .unwrap_or_else(|| DEFAULT_COMMIT_REMINDER_PROMPT.to_string());
        let opencode_memory = executor_action.base_executor() == Some(BaseCodingAgent::OpencodeV2)
            && config.agent_memory_sync.enabled
            && config
                .agent_memory_sync
                .agents
                .contains(&AgentMemoryKind::OpencodeV2);
        drop(config);
        // Only into an existing root: creating it would resurrect a moved or
        // deleted in-place checkout as an empty directory.
        let scratch_dir = if current_dir.is_dir() {
            utils::path::ensure_scratch_dir(&current_dir)
                .inspect_err(|e| {
                    tracing::warn!("Failed to prepare scratch dir in {:?}: {}", current_dir, e)
                })
                .ok()
        } else {
            None
        };
        if let Some(dir) = &scratch_dir {
            commit_reminder_prompt.push_str(&scratch_commit_hint(dir));
        }
        let mut env = ExecutionEnv::new(
            repo_context,
            commit_reminder_enabled,
            commit_reminder_prompt,
        );
        if executor_action.base_executor() == Some(BaseCodingAgent::Codex) {
            env.session_model_store = Some(Arc::new(ExecutionModelStore {
                db: self.db.clone(),
                execution_id: execution_process.id,
            }));
        }
        if opencode_memory
            && let Some(repo) = opencode_workspace_repo(
                &self.git,
                &repos,
                &current_dir,
                &executor_action.effective_dir(&current_dir),
                workspace.in_place,
            )
            && let Ok(remote) = self.git.get_default_remote(&repo.path)
        {
            let key = utils::repo_url::memory_repo_key(&remote.url);
            // Sync uses the oldest registration for a canonical repository key.
            // Resolve the same checkout rather than copying memory into worktrees.
            let mut candidates = Repo::list_all(&self.db.pool).await?;
            candidates.sort_by_key(|repo| (repo.created_at, repo.id));
            if let Some(source) = candidates.iter().find(|candidate| {
                candidate.id == repo.id
                    || self
                        .git
                        .get_default_remote(&candidate.path)
                        .is_ok_and(|remote| utils::repo_url::memory_repo_key(&remote.url) == key)
            }) {
                env.opencode_memory_skills = memory_skill_dirs(&source.path, &key);
            }
        }

        // Always inject workspace/session context
        env.insert("VK_WORKSPACE_ID", workspace.id.to_string());
        env.insert("VK_WORKSPACE_BRANCH", &workspace.branch);
        if let Some(dir) = &scratch_dir {
            env.insert(utils::path::SCRATCH_DIR_ENV, dir.to_string_lossy());
        }
        env.insert(
            utils::agent_cli::SESSION_ID_ENV,
            execution_process.session_id.to_string(),
        );
        env.insert(
            utils::agent_cli::EXECUTION_ID_ENV,
            execution_process.id.to_string(),
        );
        // The `vk` CLI and the MCP server find this server first, then the
        // port file; `vk` itself ships next to the server binary.
        if let Some(url) = utils::agent_cli::backend_url() {
            env.insert(utils::agent_cli::BACKEND_URL_ENV, url);
        }
        if let Some(path) = utils::agent_cli::path_with_vk(std::env::var("PATH").ok().as_deref()) {
            env.insert("PATH", path);
        }

        // Create the child and stream, add to execution tracker with timeout
        let mut spawned = tokio::time::timeout(
            Duration::from_secs(30),
            executor_action.spawn(&current_dir, approvals_service, &env),
        )
        .await
        .map_err(|_| {
            ContainerError::Other(anyhow!(
                "Timeout: process took more than 30 seconds to start"
            ))
        })??;

        if let Err(e) = self
            .track_child_msgs_in_store(execution_process.id, &mut spawned.child)
            .await
        {
            let _ = command::kill_process_group(&mut spawned.child).await;
            return Err(e);
        }

        self.add_child_to_store(execution_process.id, spawned.child)
            .await;

        // Store cancellation token for graceful shutdown
        if let Some(cancel) = spawned.cancel {
            self.add_cancellation_token(execution_process.id, cancel)
                .await;
        }

        // Store the live client handle for individual subagent control
        if let Some(handle) = spawned.subagent_handle {
            self.add_subagent_handle(execution_process.id, handle).await;
        }

        // Spawn unified exit monitor: watches OS exit and optional executor signal.
        // Its completion handling drains the queue, so an enqueue meanwhile
        // leaves the message to it; dev servers never drain.
        let drain_hold = (execution_process.run_reason != ExecutionProcessRunReason::DevServer)
            .then(|| {
                self.queued_message_service
                    .hold_drain(execution_process.session_id)
            });
        // Publish ownership before a fast monitor can resume deferred completion.
        let mut monitors = self.exit_monitor_handles.write().await;
        let hn = self.spawn_exit_monitor(
            &execution_process.id,
            execution_process.session_id,
            spawned.exit_signal,
            drain_hold,
        );
        monitors.insert(execution_process.id, hn);

        Ok(())
    }

    async fn stop_execution(
        &self,
        execution_process: &ExecutionProcess,
        status: ExecutionProcessStatus,
    ) -> Result<(), ContainerError> {
        // If the watcher already claimed it, fall through to the normal stop
        // path, including its late-child registration guard.
        if self
            .complete_pending_execution(
                execution_process.id,
                execution_process.session_id,
                status.clone(),
            )
            .await?
        {
            return Ok(());
        }

        let child = match self.get_child_from_store(&execution_process.id).await {
            Some(child) => child,
            None => {
                // The row is created before the child is registered. A cancelled
                // start request can leave it running forever with no child to
                // kill, so mark it stopped; `finish_execution_spawn` re-reads the
                // row after registering and kills a child that started anyway.
                let marked = ExecutionProcess::update_completion_if_running(
                    &self.db.pool,
                    execution_process.id,
                    status.clone(),
                    None,
                )
                .await?;
                // The child can also be registered between the lookup above and
                // the mark, after that re-read still saw the row running — then
                // nobody would kill it. Look again now the row is marked.
                match self.get_child_from_store(&execution_process.id).await {
                    Some(child) => child,
                    None => {
                        if marked {
                            let completed_process =
                                ExecutionProcess::find_by_id(&self.db.pool, execution_process.id)
                                    .await?
                                    .ok_or_else(|| {
                                        ContainerError::Other(anyhow!(
                                            "Execution process disappeared after stop"
                                        ))
                                    })?;
                            if let Err(error) = self
                                .events
                                .publish_execution_process_update(&completed_process)
                                .await
                            {
                                tracing::error!(
                                    execution_process_id = %execution_process.id,
                                    %error,
                                    "Failed to publish execution stop"
                                );
                            }
                            if status == ExecutionProcessStatus::Killed {
                                self.discard_queue_for_unstarted_turn(&completed_process)
                                    .await;
                            }
                        }
                        if let Some(msg) =
                            self.msg_stores.write().await.remove(&execution_process.id)
                        {
                            msg.push_finished();
                            msg.push(LogMsg::StorageFinished);
                        }
                        return Ok(());
                    }
                }
            }
        };
        let exit_code = if status == ExecutionProcessStatus::Completed {
            Some(0)
        } else {
            None
        };

        // Serialize this check with mark_ready so a late stop cannot reopen
        // a metadata barrier the monitor has already finished.
        {
            let mut active = self.session_finalization.active.write().await;
            if ExecutionProcess::find_by_id(&self.db.pool, execution_process.id)
                .await?
                .is_some_and(|process| process.status == ExecutionProcessStatus::Running)
            {
                active
                    .entry(execution_process.session_id)
                    .or_default()
                    .insert(execution_process.id);
            }
        }
        let completed_process = ExecutionProcess::update_completion(
            &self.db.pool,
            execution_process.id,
            status,
            exit_code,
        )
        .await?;
        if let Err(error) = self
            .events
            .publish_execution_process_update(&completed_process)
            .await
        {
            tracing::error!(
                execution_process_id = %execution_process.id,
                %error,
                "Failed to publish execution stop"
            );
        }

        // Try graceful cancellation first, then force kill
        if let Some(cancel) = self.take_cancellation_token(&execution_process.id).await {
            cancel.cancel();
            // The exit monitor keeps running detached; drop its handle.
            self.take_exit_monitor_handle(&execution_process.id).await;

            // The monitor also drains logs and finalizes the turn; only wait
            // for process exit here so that work cannot delay the stop response.
            let exited = async {
                while matches!(child.write().await.try_wait(), Ok(None)) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            match tokio::time::timeout(GRACEFUL_STOP_TIMEOUT, exited).await {
                Ok(()) => {
                    tracing::debug!("Process {} exited gracefully", execution_process.id);
                }
                Err(_) => {
                    tracing::debug!(
                        "Graceful shutdown timed out for process {}, force killing",
                        execution_process.id
                    );
                }
            }
        }

        {
            let mut child_guard = child.write().await;
            if let Err(e) = command::kill_process_group(&mut child_guard).await {
                tracing::error!(
                    "Failed to stop execution process {}: {}",
                    execution_process.id,
                    e
                );
                return Err(e);
            }
        }
        self.remove_child_from_store(&execution_process.id).await;
        self.remove_subagent_handle(&execution_process.id).await;

        // The exit monitor owns output drain, normalizer shutdown, storage
        // shutdown, and MsgStore removal. Do not race that pipeline here:
        // terminating storage early can discard normalized metadata produced
        // after a slow forwarder finishes.

        tracing::debug!(
            "Execution process {} stopped successfully",
            execution_process.id
        );

        // Record after-head commit OID (best-effort)
        self.update_after_head_commits(execution_process.id).await;

        Ok(())
    }

    async fn stream_diff(
        &self,
        workspace: &Workspace,
        stats_only: bool,
    ) -> Result<futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>, ContainerError>
    {
        let workspace_repos =
            WorkspaceRepo::find_by_workspace_id(&self.db.pool, workspace.id).await?;
        let target_branches: HashMap<_, _> = workspace_repos
            .iter()
            .map(|wr| (wr.repo_id, wr.target_branch.clone()))
            .collect();

        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db.pool, workspace.id).await?;

        let mut streams = Vec::new();

        // A worktree-deleted workspace (archived / cleaned up) has no live
        // checkout to diff. Recreating it here is undesirable (it's archived)
        // and can fail indefinitely when its branch is now held by another
        // worktree — which spun a fail-retry loop in the diff WS. Show an empty
        // diff instead. In-place workspaces never have a deletable worktree.
        if workspace.worktree_deleted && !workspace.in_place {
            return Ok(Box::pin(futures::stream::empty()));
        }

        let container_ref = self.ensure_container_exists(workspace).await?;
        let workspace_root = PathBuf::from(container_ref);

        for repo in repositories {
            // In-place ("quick chat") workspaces run in the repo root itself, so
            // the worktree path IS `container_ref` (not a per-repo subdir). The
            // workspace branch equals the repo's current branch, so the diff base
            // resolves to HEAD and the Changes view shows uncommitted edits.
            let worktree_path = if workspace.in_place {
                workspace_root.clone()
            } else {
                workspace_root.join(&repo.name)
            };
            let branch = &workspace.branch;

            let Some(target_branch) = target_branches.get(&repo.id) else {
                tracing::warn!(
                    "Skipping diff stream for repo {}: no target branch configured",
                    repo.name
                );
                continue;
            };

            let base_commit = match self
                .git()
                .get_base_commit(&repo.path, branch, target_branch)
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        "Skipping diff stream for repo {}: failed to get base commit: {}",
                        repo.name,
                        e
                    );
                    continue;
                }
            };

            let stream = self
                .create_live_diff_stream(diff_stream::DiffStreamArgs {
                    git_service: self.git().clone(),
                    db: self.db().clone(),
                    workspace_id: workspace.id,
                    repo_id: repo.id,
                    repo_path: repo.path.clone(),
                    worktree_path: worktree_path.clone(),
                    branch: branch.to_string(),
                    target_branch: target_branch.clone(),
                    base_commit: base_commit.clone(),
                    stats_only,
                    path_prefix: Some(repo.name.clone()),
                })
                .await?;

            streams.push(Box::pin(stream));
        }

        if streams.is_empty() {
            return Ok(Box::pin(futures::stream::empty()));
        }

        // Merge all streams into one
        Ok(Box::pin(futures::stream::select_all(streams)))
    }

    async fn try_commit_changes(&self, ctx: &ExecutionContext) -> Result<bool, ContainerError> {
        // In-place ("quick chat") runs leave the agent's edits uncommitted in the
        // user's working tree for them to review and commit with their own git.
        if ctx.workspace.in_place {
            return Ok(false);
        }

        if !matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent | ExecutionProcessRunReason::CleanupScript,
        ) {
            return Ok(false);
        }

        let container_ref = ctx
            .workspace
            .container_ref
            .as_ref()
            .ok_or_else(|| ContainerError::Other(anyhow!("Container reference not found")))?;
        let workspace_root = PathBuf::from(container_ref);

        if matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::CodingAgent
        ) {
            self.publish_turn_conflicts(ctx, &workspace_root);
        }

        let repos_with_changes = self.check_repos_for_changes(&workspace_root, &ctx.repos)?;
        if repos_with_changes.is_empty() {
            tracing::debug!("No changes to commit in any repository");
            return Ok(false);
        }

        let message = self
            .get_commit_message(ctx, &workspace_root, &repos_with_changes)
            .await;
        Ok(self.commit_repos(repos_with_changes, &message))
    }

    /// Copy files from the original project directory to the worktree.
    /// Skips files that already exist at target with same size.
    async fn copy_project_files(
        &self,
        source_dir: &Path,
        target_dir: &Path,
        copy_files: &str,
    ) -> Result<(), ContainerError> {
        let source_dir = source_dir.to_path_buf();
        let target_dir = target_dir.to_path_buf();
        let copy_files = copy_files.to_string();

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::task::spawn_blocking(move || {
                copy::copy_project_files_impl(&source_dir, &target_dir, &copy_files)
            }),
        )
        .await
        .map_err(|_| ContainerError::Other(anyhow!("Copy project files timed out after 30s")))?
        .map_err(|e| ContainerError::Other(anyhow!("Copy files task failed: {e}")))?
    }

    async fn kill_all_running_processes(&self) -> Result<(), ContainerError> {
        tracing::info!("Killing all running processes");
        // Before any kill: its exit handler must find the queue kept.
        self.queued_message_service.begin_shutdown();
        let running_processes = ExecutionProcess::find_running(&self.db.pool).await?;

        tracing::info!(
            "Found {} running processes to kill",
            running_processes.len()
        );

        for process in running_processes {
            tracing::info!(
                "Killing process: id={}, run_reason={:?}",
                process.id,
                process.run_reason
            );
            if let Err(error) = self
                .stop_execution(&process, ExecutionProcessStatus::Killed)
                .await
            {
                tracing::error!(
                    "Failed to cleanly kill running execution process {:?}: {:?}",
                    process,
                    error
                );
            } else {
                tracing::info!("Successfully killed process: id={}", process.id);
            }
        }

        Ok(())
    }

    async fn vibe_retry_merge(
        &self,
        workspace: &Workspace,
        expected_generation: i64,
        fresh: bool,
    ) -> Result<(), ContainerError> {
        let pool = &self.db.pool;
        let run = VibeRun::find_by_workspace_id(pool, workspace.id)
            .await
            .map_err(|e| ContainerError::Other(anyhow!("vibe: load run failed: {e}")))?
            .ok_or_else(|| ContainerError::Other(anyhow!("vibe: workspace has no vibe run")))?;
        if run.generation != expected_generation
            || run.phase != VibePhase::Merging.as_str()
            || (fresh && run.last_error.is_some())
        {
            return Ok(());
        }
        if run.review_session_id.is_none() {
            return Err(ContainerError::Other(anyhow!(
                "vibe: the run has no review session"
            )));
        }
        let (run, retry) = if fresh {
            let run = VibeRun {
                merge_wait_since: None,
                merge_wait_attempts: 0,
                ..run
            };
            (run, 0)
        } else {
            // The caller saw a due wait; a step may have merged or blocked the
            // run since, or the review session reported a turn the worker has
            // not answered yet (a retry would start a new generation and drop it).
            if run.phase != VibePhase::Merging.as_str()
                || run.merge_retry_at.is_none()
                || run.pending.is_some()
            {
                return Ok(());
            }
            if !VibeRun::retry(pool, &run, None)
                .await
                .map_err(|e| ContainerError::Other(anyhow!("vibe: claim retry failed: {e}")))?
            {
                return Ok(());
            }
            let retry = run.merge_retries as u32;
            let run = VibeRun {
                generation: run.generation + 1,
                ..run
            };
            (run, retry)
        };
        self.vibe_attempt_merge(workspace, &run, retry).await
    }

    async fn vibe_step(
        &self,
        workspace: &Workspace,
        run: &VibeRun,
        step: VibeStep,
    ) -> Result<(), ContainerError> {
        let pool = &self.db.pool;
        let workspace_id = workspace.id;
        let session = |id: Option<Uuid>| async move {
            let id = id.ok_or_else(|| ContainerError::Other(anyhow!("vibe: no session to use")))?;
            Session::find_by_id(pool, id)
                .await?
                .ok_or_else(|| ContainerError::Other(anyhow!("vibe: session {id} not found")))
        };
        match step {
            VibeStep::StartReview { source_session } => {
                let source = session(Some(source_session)).await?;
                let prompt =
                    vibe_orchestrator::with_review_preamble(vibe_orchestrator::PROMPT_REVIEW_A);
                self.vibe_start_review_session(workspace, &source, &prompt, None)
                    .await?;
            }
            VibeStep::SendPrompt {
                kind,
                session: turn_session,
                execution,
                waited_minutes,
            } => {
                let target = session(if kind.to_turn_session() {
                    turn_session
                } else {
                    run.review_session_id
                })
                .await?;
                let in_review = run.phase != VibePhase::Coding.as_str();
                // Each prompt spends a turn of its phase, or a merge retry.
                enum Spends {
                    CodingTurn,
                    ReviewTurn,
                    MergeRetry,
                }
                let (prompt, spends) = match kind {
                    PromptKind::Continue => (
                        vibe_orchestrator::with_coding_preamble(vibe_orchestrator::PROMPT_CONTINUE),
                        Spends::CodingTurn,
                    ),
                    PromptKind::PlanReview => {
                        // The request is this host's `@plan-review` template.
                        let template = Tag::find_all(pool)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .find(|tag| tag.tag_name == vibe_orchestrator::PLAN_REVIEW_TEMPLATE)
                            .map(|tag| tag.content);
                        (
                            vibe_orchestrator::with_coding_preamble(
                                &vibe_orchestrator::plan_review_prompt(
                                    template.as_deref(),
                                    run.task_id,
                                ),
                            ),
                            Spends::CodingTurn,
                        )
                    }
                    PromptKind::ReviewFollowup => (
                        vibe_orchestrator::with_review_preamble(vibe_orchestrator::PROMPT_REVIEW_B),
                        Spends::ReviewTurn,
                    ),
                    PromptKind::ResolveConflict => (
                        vibe_orchestrator::with_review_preamble(vibe_orchestrator::PROMPT_CONFLICT),
                        Spends::MergeRetry,
                    ),
                    PromptKind::HandMergeFailure => (
                        vibe_orchestrator::with_review_preamble(
                            &vibe_orchestrator::merge_handoff_prompt(
                                run.last_error.as_deref().unwrap_or_default(),
                                waited_minutes,
                            ),
                        ),
                        Spends::MergeRetry,
                    ),
                    PromptKind::CleanupFix => {
                        let log = match execution {
                            Some(id) => self.vibe_cleanup_failure_log(id).await,
                            None => String::new(),
                        };
                        let body = vibe_orchestrator::cleanup_fix_prompt(&log);
                        if in_review {
                            (
                                vibe_orchestrator::with_review_preamble(&body),
                                Spends::ReviewTurn,
                            )
                        } else {
                            (
                                vibe_orchestrator::with_coding_preamble(&body),
                                Spends::CodingTurn,
                            )
                        }
                    }
                };
                // Marked before the send: the turn it starts reports it, however
                // soon it ends. A send that failed leaves no mark.
                let _ = VibeRun::set_last_prompt(pool, workspace_id, Some(kind.as_str())).await;
                if let Err(e) = self.vibe_send_followup(workspace, &target, &prompt).await {
                    let _ = VibeRun::set_last_prompt(pool, workspace_id, None).await;
                    return Err(e);
                }
                // Counted once the prompt went out: a send that failed (and is
                // tried again) spends nothing.
                let _ = match spends {
                    Spends::CodingTurn => {
                        VibeRun::set_coding_turns(pool, workspace_id, run.coding_turns + 1).await
                    }
                    Spends::ReviewTurn => {
                        VibeRun::set_review_turns(pool, workspace_id, run.review_turns + 1).await
                    }
                    Spends::MergeRetry => {
                        VibeRun::set_merge_retries(
                            pool,
                            workspace_id,
                            run.generation,
                            run.merge_retries + 1,
                        )
                        .await
                    }
                };
            }
            VibeStep::Merge { retry } => self.vibe_attempt_merge(workspace, run, retry).await?,
            VibeStep::Block { reason } => self.vibe_block(workspace, run, &reason).await,
            VibeStep::Finish => self.vibe_finish(workspace, run).await,
        }
        Ok(())
    }

    /// Manually drive a workspace into the automated `vibe` review phase, as if
    /// its coding agent had just emitted `VIBE_RESULT: done`. Used by the "review"
    /// button next to send: it materializes the run row (so the review verdict →
    /// merge half of the workflow takes over), attaches the `vibe` issue tag,
    /// and spawns the dedicated review session.
    async fn vibe_manual_start_review(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_config: Option<ExecutorConfig>,
        mut pr: Option<PrRequest>,
    ) -> Result<Session, ContainerError> {
        if let Some(pr) = &pr {
            services::services::vibe_pr_bases::resolve(
                &self.db.pool,
                &self.git,
                workspace,
                None,
                Some(&pr.bases),
                false,
            )
            .await
            .map_err(|reason| ContainerError::Other(anyhow!(reason)))?;
        }
        let Some(task_id) = workspace.task_id else {
            return Err(ContainerError::Other(anyhow!(
                "vibe: cannot start review for a workspace with no linked issue"
            )));
        };
        let Some(client) = self.remote_client.clone() else {
            return Err(ContainerError::Other(anyhow!(
                "vibe: remote client unavailable, cannot start review"
            )));
        };

        // Materialize the run row so the rest of the automated workflow (review
        // verdict → merge) takes over from here, exactly as it would after an
        // organic `VIBE_RESULT: done`.
        VibeRun::get_or_create(&self.db.pool, workspace.id, task_id)
            .await
            .map_err(|e| ContainerError::Other(anyhow!("vibe get_or_create failed: {e}")))?;

        // Best-effort `vibe` tag opting the issue into the workflow. A cloud
        // round trip the review session doesn't depend on, so it runs off the
        // request path.
        {
            let this = self.clone();
            let client = client.clone();
            tokio::spawn(async move {
                this.vibe_tag(&client, task_id, vibe_orchestrator::TAG_VIBE)
                    .await;
            });
        }

        // Answer with the review session as soon as it exists so the UI can
        // switch to it; the agent spawn follows in the background. A start that
        // fails there blocks the run (as the workflow's Block does), so the run
        // shows as stopped instead of sitting in `review` with no reviewer.
        let prompt = vibe_orchestrator::with_review_preamble(vibe_orchestrator::PROMPT_REVIEW_A);
        let (review_session, executor_config) = self
            .vibe_create_review_session(workspace, session, executor_config)
            .await?;
        // The phase moves now, not after the spawn: the caller reads it right
        // away and would otherwise see a previous run's `blocked` / `done`.
        // The PR, if asked for, is drafted by the agent the review runs with.
        if let Some(pr) = pr.as_mut() {
            pr.executor_config = Some(executor_config.clone());
        }
        VibeRun::begin_review(&self.db.pool, workspace.id, review_session.id, pr.as_ref())
            .await
            .map_err(|e| ContainerError::Other(anyhow!("vibe begin_review failed: {e}")))?;
        {
            let this = self.clone();
            let workspace = workspace.clone();
            let review = review_session.clone();
            tokio::spawn(async move {
                if let Err(e) = this
                    .vibe_spawn_review_agent(&workspace, &review, &prompt, executor_config)
                    .await
                {
                    tracing::error!(
                        "vibe: manual review for workspace {} failed to start: {}",
                        workspace.id,
                        e
                    );
                    let _ = VibeRun::set_phase(
                        &this.db.pool,
                        workspace.id,
                        VibePhase::Blocked.as_str(),
                    )
                    .await;
                    this.vibe_tag(&client, task_id, vibe_orchestrator::TAG_BLOCK)
                        .await;
                }
            });
        }
        Ok(review_session)
    }
}
fn success_exit_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatusExt::from_raw(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatusExt::from_raw(0)
    }
}

fn opencode_workspace_repo<'a>(
    git: &GitService,
    repos: &'a [Repo],
    workspace_root: &Path,
    cwd: &Path,
    in_place: bool,
) -> Option<&'a Repo> {
    let root = workspace_root.canonicalize().ok()?;
    let cwd = cwd.canonicalize().ok()?;
    if !cwd.starts_with(&root) {
        return None;
    }
    let common = |path: &Path| {
        git.get_common_dir(path)
            .ok()
            .and_then(|path| path.canonicalize().ok())
    };
    let matches = |checkout: &Path, repo: &Repo| {
        common(checkout).is_some_and(|dir| common(&repo.path).as_ref() == Some(&dir))
    };
    if let [repo] = repos
        && ((!in_place && cwd == root) || matches(&root, repo))
    {
        return Some(repo);
    }
    // At the parent of multiple worktrees there is no single repository to
    // lend these two skill IDs to. Only expose the selected worktree's memory.
    repos.iter().find(|repo| {
        let checkout = root.join(&repo.name);
        checkout.canonicalize().is_ok_and(|path| {
            path.starts_with(&root)
                && path != root
                && cwd.starts_with(&path)
                && matches(&path, repo)
        })
    })
}

/// How long finalization waits for an agent to draft a commit message.
const COMMIT_MESSAGE_TIMEOUT: Duration = Duration::from_secs(120);

/// The prompt of the commit reminder turn for an agent that cannot carry the
/// reminder in its own turn, or `None` when none is due. A slash command edits
/// nothing for the reminder to be about, and a turn that already is the
/// reminder is never answered with another one: what it leaves is committed by
/// Vibe Kanban.
fn commit_reminder_follow_up(
    agent: BaseCodingAgent,
    turn_prompt: Option<&str>,
    configured_prompt: &str,
    reminder_prompt: &str,
    status: &str,
) -> Option<String> {
    let prompt = turn_prompt.unwrap_or_default();
    (agent.commit_reminder_is_a_follow_up_turn()
        && !status.trim().is_empty()
        && !prompt.starts_with(configured_prompt)
        && parse_slash_command::<SlashCommandCall<'_>>(prompt).is_none())
    .then(|| format!("{reminder_prompt}\n{status}"))
}

fn default_agent_commit_message(workspace_id: Uuid) -> String {
    format!("Commit changes from coding agent for workspace {workspace_id}")
}

#[cfg(test)]
mod tests {
    use db::models::scratch::DraftFollowUpData;
    use executors::logs::{
        NormalizedEntry, NormalizedEntryError, RateLimitInfo, utils::patch::ConversationPatch,
    };

    use super::*;

    fn rate_limit_msg(resets_at: Option<&str>) -> LogMsg {
        LogMsg::JsonPatch(ConversationPatch::add_normalized_entry(
            0,
            NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::RateLimitInfo(RateLimitInfo {
                    limit_reached: true,
                    resets_at: resets_at.map(str::to_string),
                    scope: Some("5h".to_string()),
                }),
                content: "Usage rate limit reached".to_string(),
                metadata: None,
            },
        ))
    }

    #[test]
    fn result_sentinel_is_read_from_the_last_message_only() {
        let message = |index, content: &str| {
            LogMsg::JsonPatch(ConversationPatch::add_normalized_entry(
                index,
                NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::AssistantMessage,
                    content: content.to_string(),
                    metadata: None,
                },
            ))
        };
        // The final message is only a summary: no sentinel, even though an
        // earlier message of the turn mentioned one.
        let msgs = vec![
            message(0, "I will end with VIBE_RESULT: approve"),
            message(1, "```vibe-status\nDone.\n```"),
        ];
        assert_eq!(
            LocalContainerService::last_assistant_message_full_from_msgs(&msgs).as_deref(),
            Some("")
        );
        let msgs = vec![
            message(0, "earlier"),
            message(1, "```vibe-status\nDone.\n```\nVIBE_RESULT: approve"),
        ];
        assert_eq!(
            LocalContainerService::last_assistant_message_full_from_msgs(&msgs).as_deref(),
            Some("VIBE_RESULT: approve")
        );
    }

    #[test]
    fn rate_limit_reset_hint_detects_in_memory_patch() {
        let reset_at = "2026-06-18T12:00:00+00:00";
        let msgs = vec![rate_limit_msg(Some(reset_at))];

        assert_eq!(
            LocalContainerService::rate_limit_reset_hint_from_msgs(&msgs),
            Some(Some(reset_at.to_string()))
        );
    }

    #[test]
    fn rate_limit_reset_hint_requires_limit_reached_entry() {
        let msgs = vec![LogMsg::Stdout("not a rate-limit patch".to_string())];

        assert_eq!(
            LocalContainerService::rate_limit_reset_hint_from_msgs(&msgs),
            None
        );
    }

    #[test]
    fn capacity_error_only_counts_error_entries() {
        let entry = |entry_type, content: &str| {
            LogMsg::JsonPatch(ConversationPatch::add_normalized_entry(
                0,
                NormalizedEntry {
                    timestamp: None,
                    entry_type,
                    content: content.to_string(),
                    metadata: None,
                },
            ))
        };
        // Codex stderr form, and the app-server `ServerNotification::Error`
        // form — the one real capacity failures actually take.
        let capacity = "Error: Selected model is at capacity\n";
        let capacity_app_server =
            "Error: Selected model is at capacity. Please try a different model.";

        for content in [capacity, capacity_app_server] {
            assert!(LocalContainerService::capacity_error_in_msgs(&[entry(
                NormalizedEntryType::ErrorMessage {
                    error_type: NormalizedEntryError::Other,
                },
                content,
            )]));
        }
        // An agent quoting the phrase is not a failed turn.
        assert!(!LocalContainerService::capacity_error_in_msgs(&[entry(
            NormalizedEntryType::AssistantMessage,
            capacity,
        )]));
        assert!(!LocalContainerService::capacity_error_in_msgs(&[entry(
            NormalizedEntryType::ErrorMessage {
                error_type: NormalizedEntryError::Other,
            },
            "Error: something else\n",
        )]));
    }

    #[test]
    fn resume_at_uses_reported_reset_plus_margin() {
        // The exact epoch from the live failure: resetsAt 1785751800.
        let reset = "2026-08-03T10:10:00+00:00";
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-03T09:21:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let resume_at = LocalContainerService::resume_at_from_hint(Some(reset), now);
        // reset + 60s margin, precisely — not the 5h fallback.
        assert_eq!(resume_at.to_rfc3339(), "2026-08-03T10:11:00+00:00");
    }

    #[test]
    fn resume_at_falls_back_when_reset_is_past_or_missing() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-03T12:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let fallback =
            now + chrono::Duration::seconds(LocalContainerService::RATE_LIMIT_RESUME_DELAY_SECS);
        // A reset already in the past is ignored in favor of the conservative
        // window, so a stale hint can never schedule a resume in the past.
        assert_eq!(
            LocalContainerService::resume_at_from_hint(Some("2026-08-03T10:10:00+00:00"), now),
            fallback
        );
        // No hint at all -> same conservative window.
        assert_eq!(
            LocalContainerService::resume_at_from_hint(None, now),
            fallback
        );
    }

    #[tokio::test]
    async fn session_finalization_barrier_waits_for_every_active_process() {
        let barrier = SessionFinalizationBarrier::default();
        let session_id = Uuid::new_v4();
        let first_execution_id = Uuid::new_v4();
        let second_execution_id = Uuid::new_v4();

        barrier.mark_active(session_id, first_execution_id).await;
        barrier.mark_active(session_id, second_execution_id).await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(10),
                barrier.wait_until_ready(session_id)
            )
            .await
            .is_err()
        );

        barrier.mark_ready(session_id, first_execution_id).await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(10),
                barrier.wait_until_ready(session_id)
            )
            .await
            .is_err()
        );

        barrier.mark_ready(session_id, second_execution_id).await;
        tokio::time::timeout(
            Duration::from_millis(10),
            barrier.wait_until_ready(session_id),
        )
        .await
        .expect("barrier should open after every process is ready");
    }

    #[tokio::test]
    async fn session_finalization_barrier_registers_an_execution_idempotently() {
        let barrier = SessionFinalizationBarrier::default();
        let session_id = Uuid::new_v4();
        let execution_id = Uuid::new_v4();

        barrier.mark_active(session_id, execution_id).await;
        barrier.mark_active(session_id, execution_id).await;
        barrier.mark_ready(session_id, execution_id).await;

        tokio::time::timeout(
            Duration::from_millis(10),
            barrier.wait_until_ready(session_id),
        )
        .await
        .expect("one ready transition should clear duplicate registrations");
    }

    #[tokio::test]
    async fn output_pipeline_barrier_handles_ready_before_and_after_wait() {
        let barrier = Arc::new(OutputPipelineBarrier::default());
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();

        barrier.mark_ready(first).await;
        tokio::time::timeout(Duration::from_millis(10), barrier.wait_until_ready(first))
            .await
            .expect("an already-ready pipeline should not block");

        let waiting = tokio::spawn({
            let barrier = barrier.clone();
            async move { barrier.wait_until_ready(second).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        barrier.mark_ready(second).await;
        tokio::time::timeout(Duration::from_millis(10), waiting)
            .await
            .expect("pipeline waiter should be notified")
            .expect("pipeline waiter should not panic");
    }

    /// Codex's app server stays up after `turn/completed`, so the exit monitor
    /// kills it and drains stdout before it reaches the queue. The live subagent
    /// handle stays registered until the monitor ends; if it kept the stdout
    /// writer open, every queued follow-up would wait out the drain timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn codex_turn_completion_reaches_the_queue_without_the_drain_timeout() {
        use db::models::{
            execution_process::CreateExecutionProcess, scratch::DraftFollowUpData,
            workspace::CreateWorkspace,
        };
        use executors::{
            executors::{CodingAgent, StandardCodingAgentExecutor},
            profile::{ExecutorConfigs, ExecutorProfileId},
        };

        // Answers one turn with a tool output, a subagent event and a final
        // message, then idles like the real one.
        const FAKE_APP_SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/^{"method":"[^"]*","id":\([0-9]*\).*/\1/p')
  case "$line" in
    '{"method":"initialize"'*)
      echo "{\"id\":$id,\"result\":{\"userAgent\":\"fake\",\"codexHome\":\"/tmp\",\"platformFamily\":\"unix\",\"platformOs\":\"test\"}}" ;;
    '{"method":"account/read"'*)
      echo "{\"id\":$id,\"result\":{\"requiresOpenaiAuth\":false}}" ;;
    '{"method":"thread/start"'*)
      echo "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"t\",\"sessionId\":\"t\",\"preview\":\"\",\"ephemeral\":false,\"modelProvider\":\"fake\",\"createdAt\":0,\"updatedAt\":0,\"status\":{\"type\":\"idle\"},\"cwd\":\"/tmp\",\"cliVersion\":\"0\",\"source\":\"appServer\",\"turns\":[]},\"model\":\"fake\",\"modelProvider\":\"fake\",\"cwd\":\"/tmp\",\"approvalPolicy\":\"never\",\"approvalsReviewer\":\"user\",\"sandbox\":{\"type\":\"dangerFullAccess\"}}}" ;;
    '{"method":"turn/start"'*)
      echo "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"u\",\"items\":[],\"status\":\"inProgress\"}}}"
      echo '{"method":"item/completed","params":{"threadId":"t","turnId":"u","completedAtMs":0,"item":{"type":"commandExecution","id":"c","command":"true","cwd":"/tmp","status":"completed","commandActions":[],"aggregatedOutput":"TOOL_OUTPUT","exitCode":0}}}'
      echo '{"method":"item/completed","params":{"threadId":"child","turnId":"x","completedAtMs":0,"item":{"type":"agentMessage","id":"s","text":"SUBAGENT_NOTE"}}}'
      echo '{"method":"item/completed","params":{"threadId":"t","turnId":"u","completedAtMs":0,"item":{"type":"agentMessage","id":"m","text":"FINAL_ANSWER"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"u","items":[],"status":"completed"}}}' ;;
  esac
done
"#;

        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join("app-server.sh");
        std::fs::write(&server, FAKE_APP_SERVER).unwrap();
        let Some(CodingAgent::Codex(mut codex)) = ExecutorConfigs::from_defaults()
            .get_coding_agent(&ExecutorProfileId::new(BaseCodingAgent::Codex))
        else {
            panic!("default Codex profile");
        };
        codex.cmd.base_command_override = Some(format!("sh {}", server.display()));

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/codex-queue".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: Some(BaseCodingAgent::Codex.to_string()),
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        let process = ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id: session.id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        prompt: "hi".into(),
                        executor_config: ExecutorConfig::new(BaseCodingAgent::Codex),
                        working_dir: None,
                        handoff_from: None,
                        handoff_session_id: None,
                        handoff_user_prompt: None,
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            Uuid::new_v4(),
            &[],
        )
        .await
        .unwrap();

        let container = container_on(pool.clone());

        // Same wiring as `start_execution`.
        let store = Arc::new(MsgStore::new());
        container
            .msg_stores
            .write()
            .await
            .insert(process.id, store.clone());
        let env = ExecutionEnv::new(Default::default(), false, String::new());
        let mut spawned = codex.spawn(dir.path(), "hi", &env).await.unwrap();
        container
            .track_child_msgs_in_store(process.id, &mut spawned.child)
            .await
            .unwrap();
        container
            .store_normalizer_handles(process.id, codex.normalize_logs(store.clone(), dir.path()))
            .await;
        container
            .add_child_to_store(process.id, spawned.child)
            .await;
        container
            .add_subagent_handle(process.id, spawned.subagent_handle.unwrap())
            .await;
        container.mark_output_pipeline_ready(process.id).await;
        // Another executor fails to start before creating a process row.
        container.queued_message_service.enqueue(
            session.id,
            DraftFollowUpData {
                message: "next".into(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                handoff: false,
                autopilot_policy: false,
            },
        );

        // The monitor attempts the queued follow-up last; ~4s of it is the kill.
        tokio::time::timeout(
            Duration::from_secs(20),
            container.spawn_exit_monitor(
                &process.id,
                session.id,
                spawned.exit_signal,
                Some(container.queued_message_service.hold_drain(session.id)),
            ),
        )
        .await
        .expect("the queued follow-up waited for the stdout drain timeout")
        .unwrap();

        // A failed follow-up is restored for an explicit retry. Its error proves
        // the monitor reached the queue without waiting for the drain timeout.
        let queued = container.queued_message_service.get_queued(session.id);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].data.message, "next");
        assert!(queued[0].start_error.is_some());
        assert!(
            container
                .queued_message_service
                .take_next(session.id)
                .is_none()
        );
        let process = ExecutionProcess::find_by_id(&pool, process.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(process.status, ExecutionProcessStatus::Completed);
        let history = store.get_history();
        let stdout: String = history
            .iter()
            .filter_map(|msg| match msg {
                LogMsg::Stdout(chunk) => Some(chunk.as_str()),
                _ => None,
            })
            .collect();
        for line in [
            "TOOL_OUTPUT",
            "SUBAGENT_NOTE",
            "FINAL_ANSWER",
            "turn/completed",
        ] {
            assert!(stdout.contains(line), "{line} missing from the saved logs");
        }
        assert!(history.iter().any(|msg| {
            matches!(msg, LogMsg::JsonPatch(patch)
            if extract_normalized_entry_from_patch(patch).is_some_and(|(_, entry)| {
                matches!(entry.entry_type, NormalizedEntryType::AssistantMessage)
                    && entry.content == "FINAL_ANSWER"
            }))
        }));
    }

    /// Regression for the "no changes made" early-finalize path (scenario A).
    ///
    /// A coding agent that completes successfully *without* making changes is
    /// still a terminal turn whose queued follow-up must be executed, not left
    /// stuck in the in-memory queue forever. Both the normal `should_finalize`
    /// path and the no-changes early-finalize path now run through
    /// `finalize_with_queued_followup`, which consumes the queue iff this
    /// predicate holds — so a `Completed` status (the no-changes success case)
    /// must execute the queue; only `Failed`/`Killed` discard it.
    #[test]
    fn completed_turn_executes_queued_followup_even_without_changes() {
        assert!(LocalContainerService::should_execute_queued_message(
            &ExecutionProcessStatus::Completed
        ));
        assert!(!LocalContainerService::should_execute_queued_message(
            &ExecutionProcessStatus::Failed
        ));
        assert!(!LocalContainerService::should_execute_queued_message(
            &ExecutionProcessStatus::Killed
        ));
    }

    #[test]
    fn agent_image_cache_prune_evicts_oldest_and_leaves_foreign_files() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, len: usize, age_secs: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![b'x'; len]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age_secs))
                .unwrap();
        };
        write("agent-oldest.png", 100, 300);
        write("agent-middle.png", 100, 200);
        write("agent-newest.png", 100, 100);
        write("not-ours.png", 100, 400);

        // Under budget: nothing is touched.
        let stats = prune_agent_image_cache(dir.path(), 1_000).unwrap();
        assert_eq!(stats.removed_files, 0);
        assert_eq!(stats.retained_bytes, 300, "foreign files are not counted");

        // Over budget: oldest go first, and only ours are eligible.
        let stats = prune_agent_image_cache(dir.path(), 150).unwrap();
        assert_eq!(stats.removed_files, 2);
        assert_eq!(stats.removed_bytes, 200);
        assert_eq!(stats.retained_bytes, 100);
        assert!(!dir.path().join("agent-oldest.png").exists());
        assert!(!dir.path().join("agent-middle.png").exists());
        assert!(dir.path().join("agent-newest.png").exists());
        assert!(dir.path().join("not-ours.png").exists());

        // A cache that was never created is not an error.
        let missing = dir.path().join("nope");
        assert_eq!(
            prune_agent_image_cache(&missing, 0).unwrap().removed_files,
            0
        );
    }

    #[test]
    fn stale_cargo_cleanup_keeps_dependencies_source_release_and_busy_targets() {
        let root = tempfile::tempdir().unwrap();
        let root_debug = root.path().join("target/debug");
        let nested_debug = root.path().join("crates/remote/target/debug");
        let busy_debug = root.path().join("other/target/debug");
        for debug in [&root_debug, &nested_debug, &busy_debug] {
            std::fs::create_dir_all(debug.join("incremental")).unwrap();
            std::fs::write(debug.join(".cargo-lock"), []).unwrap();
            std::fs::write(debug.join("incremental/artifact"), b"cache").unwrap();
            for path in ["deps/dependency.rlib", "build/output", ".fingerprint/state"] {
                std::fs::create_dir_all(debug.join(path).parent().unwrap()).unwrap();
                std::fs::write(debug.join(path), b"keep").unwrap();
            }
            std::fs::write(debug.join("server"), b"binary").unwrap();
        }
        std::fs::create_dir_all(root.path().join("target/release")).unwrap();
        std::fs::write(root.path().join("target/release/keep"), b"release").unwrap();
        std::fs::write(root.path().join("source.rs"), b"source").unwrap();

        let busy_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(busy_debug.join(".cargo-lock"))
            .unwrap();
        busy_lock.try_lock().unwrap();

        let first = prune_stale_cargo_debug_caches(root.path()).unwrap();
        assert_eq!(first.removed_targets, 2);
        assert_eq!(first.busy_targets, 1);
        assert!(first.removed_bytes > 0);
        assert!(!root_debug.join("incremental/artifact").exists());
        assert!(!nested_debug.join("incremental/artifact").exists());
        assert!(root_debug.join(".cargo-lock").exists());
        assert!(nested_debug.join(".cargo-lock").exists());
        assert!(busy_debug.join("incremental/artifact").exists());
        drop(busy_lock);
        let second = prune_stale_cargo_debug_caches(root.path()).unwrap();
        assert_eq!(second.removed_targets, 1);
        assert_eq!(second.busy_targets, 0);
        assert!(!busy_debug.join("incremental/artifact").exists());
        for debug in [&root_debug, &nested_debug, &busy_debug] {
            for path in ["deps/dependency.rlib", "build/output", ".fingerprint/state"] {
                assert_eq!(std::fs::read(debug.join(path)).unwrap(), b"keep");
            }
            assert_eq!(std::fs::read(debug.join("server")).unwrap(), b"binary");
        }
        assert_eq!(
            prune_stale_cargo_debug_caches(root.path())
                .unwrap()
                .removed_targets,
            0
        );
        assert_eq!(
            std::fs::read(root.path().join("target/release/keep")).unwrap(),
            b"release"
        );
        assert_eq!(
            std::fs::read(root.path().join("source.rs")).unwrap(),
            b"source"
        );
    }

    #[test]
    fn extra_cargo_cache_cleanup_enforces_size_and_free_space_limits() {
        fn target(root: &Path, name: &str, bytes: usize) -> PathBuf {
            let target = root.join(name);
            let debug = target.join("debug");
            std::fs::create_dir_all(debug.join("incremental")).unwrap();
            std::fs::write(debug.join(".cargo-lock"), []).unwrap();
            std::fs::write(debug.join("incremental/cache"), vec![0; bytes]).unwrap();
            std::fs::create_dir_all(debug.join("deps")).unwrap();
            std::fs::write(debug.join("deps/keep"), b"dependency").unwrap();
            target
        }

        let size_root = tempfile::tempdir().unwrap();
        let large = target(size_root.path(), "large", 30);
        let medium = target(size_root.path(), "medium", 20);
        let small = target(size_root.path(), "small", 10);
        let report = prune_extra_cargo_targets(
            vec![small.clone(), medium.clone(), large.clone()],
            100,
            55,
            0,
        )
        .unwrap();
        assert_eq!(report.total_bytes_before, 90);
        assert_eq!(report.stats.removed_targets, 2);
        assert_eq!(report.stats.removed_bytes, 50);
        assert!(!large.join("debug/incremental/cache").exists());
        assert!(!medium.join("debug/incremental/cache").exists());
        assert!(small.join("debug/incremental/cache").exists());
        for target in [&large, &medium, &small] {
            assert_eq!(
                std::fs::read(target.join("debug/deps/keep")).unwrap(),
                b"dependency"
            );
        }

        let free_root = tempfile::tempdir().unwrap();
        let larger = target(free_root.path(), "larger", 10);
        let smaller = target(free_root.path(), "smaller", 8);
        let report =
            prune_extra_cargo_targets(vec![smaller.clone(), larger.clone()], 2, 100, 11).unwrap();
        assert_eq!(report.stats.removed_targets, 1);
        assert_eq!(report.stats.removed_bytes, 10);
        assert!(!larger.join("debug/incremental/cache").exists());
        assert!(smaller.join("debug/incremental/cache").exists());

        // Pressure must never fall back to deleting expensive dependencies.
        let report =
            prune_extra_cargo_targets(vec![larger.clone(), smaller.clone()], 0, 0, 100).unwrap();
        assert!(report.pressure_triggered);
        assert_eq!(report.stats.removed_bytes, 8);
        for target in [&larger, &smaller] {
            assert_eq!(
                std::fs::read(target.join("debug/deps/keep")).unwrap(),
                b"dependency"
            );
        }
        let report = prune_extra_cargo_targets(vec![larger, smaller], 0, 0, 100).unwrap();
        assert!(report.pressure_triggered);
        assert_eq!(report.stats.removed_targets, 0);
        assert_eq!(report.stats.removed_bytes, 0);
    }

    #[test]
    fn cargo_cache_cleanup_requires_an_existing_lock() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let incremental = target.join("debug/incremental");
        std::fs::create_dir_all(&incremental).unwrap();
        std::fs::write(incremental.join("artifact"), b"cache").unwrap();

        assert_eq!(prune_cargo_debug_dir(&target).unwrap().removed_targets, 0);
        assert_eq!(
            std::fs::read(incremental.join("artifact")).unwrap(),
            b"cache"
        );
        assert!(!target.join("debug/.cargo-lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cargo_cache_cleanup_skips_symlinked_paths() {
        for relative in [
            "target",
            "target/debug",
            "target/debug/incremental",
            "target/debug/.cargo-lock",
        ] {
            let root = tempfile::tempdir().unwrap();
            let target = root.path().join("target");
            let debug = target.join("debug");
            std::fs::create_dir_all(debug.join("incremental")).unwrap();
            std::fs::write(debug.join(".cargo-lock"), []).unwrap();
            std::fs::write(debug.join("incremental/artifact"), b"cache").unwrap();
            let path = root.path().join(relative);
            let outside = root.path().join("outside");
            std::fs::rename(&path, &outside).unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();

            assert_eq!(
                prune_cargo_debug_dir(&target).unwrap().removed_targets,
                0,
                "{relative}"
            );
            assert_eq!(
                std::fs::read(debug.join("incremental/artifact")).unwrap(),
                b"cache"
            );
        }
    }

    #[test]
    fn cargo_cache_discovery_includes_checkout_and_shared_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("crates/local-deployment")).unwrap();
        std::fs::create_dir_all(root.path().join("npx-cli/dist")).unwrap();
        std::fs::write(
            root.path().join("crates/local-deployment/Cargo.toml"),
            b"[package]",
        )
        .unwrap();
        let home = root.path().join("home");

        assert_eq!(
            checkout_cargo_target_dirs(&root.path().join("npx-cli/dist"), Some(&home)),
            vec![
                root.path().join("target"),
                root.path().join("crates/remote/target"),
                root.path().join("crates/relay-tunnel/target"),
                home.join(".cache/vk-agents-target"),
            ]
        );
    }

    #[test]
    fn docker_build_detection_ignores_non_build_commands() {
        assert!(is_docker_build_command(
            "/usr/local/bin/docker buildx build --load ."
        ));
        assert!(is_docker_build_command("docker compose -f dev.yml build"));
        assert!(is_docker_build_command("buildctl --addr local build"));
        assert!(!is_docker_build_command("docker builder prune --force"));
        assert!(!is_docker_build_command("docker ps"));
    }

    /// Decision table for [`LocalContainerService::plan_post_completion`].
    ///
    /// The scenario-A regression lives in the first case: a turn that completes
    /// successfully *without* changes (`success_or_cleanup = true`,
    /// `should_start_next = false`) must take the queue-draining finalize path
    /// (`finalize_with_queue = Some(false)`), never start a next action, and must
    /// NOT depend on `should_finalize`/`has_chained` (early-finalize wins). The
    /// original bug skipped queue consumption entirely on this path.
    #[test]
    fn plan_post_completion_decision_table() {
        // Scenario A: success, no changes -> drain queue via early finalize.
        // should_finalize/has_chained set true to prove they don't matter here.
        assert_eq!(
            LocalContainerService::plan_post_completion(true, false, true, true),
            PostCompletionPlan {
                start_next: false,
                log_skip_cleanup: true,
                finalize_with_queue: Some(false),
            }
        );

        // Success with changes, not the last action -> start next, no finalize yet.
        assert_eq!(
            LocalContainerService::plan_post_completion(true, true, false, false),
            PostCompletionPlan {
                start_next: true,
                log_skip_cleanup: false,
                finalize_with_queue: None,
            }
        );

        // A failed/stopped cleanup with more chained -> finalize once, carrying
        // has_chained, without starting the rest (they'd finalize again).
        assert_eq!(
            LocalContainerService::plan_post_completion(true, true, true, true),
            PostCompletionPlan {
                start_next: false,
                log_skip_cleanup: false,
                finalize_with_queue: Some(true),
            }
        );

        // Not in success block (e.g. failed/killed) but should_finalize -> finalize only.
        assert_eq!(
            LocalContainerService::plan_post_completion(false, false, true, false),
            PostCompletionPlan {
                start_next: false,
                log_skip_cleanup: false,
                finalize_with_queue: Some(false),
            }
        );

        // Nothing to do (not success, not finalizing) -> no side effects.
        assert_eq!(
            LocalContainerService::plan_post_completion(false, false, false, false),
            PostCompletionPlan {
                start_next: false,
                log_skip_cleanup: false,
                finalize_with_queue: None,
            }
        );
    }

    #[tokio::test]
    async fn stop_cancels_the_starts_in_flight_once_their_check_can_see_it() {
        let (container, session, _workspace) = queue_test_container().await;

        // A start creating its row holds the start lock: the stop waits, so the
        // row it creates is there for the stop to kill.
        let in_flight = container.watch_session_stops(session.id);
        let creating_row = container.lock_session_start(session.id).await;
        let stop = container.cancel_session_starts(session.id);
        tokio::pin!(stop);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut stop)
                .await
                .is_err()
        );
        assert!(!in_flight.has_changed().unwrap());
        drop(creating_row);
        tokio::time::timeout(Duration::from_secs(1), stop)
            .await
            .expect("stop goes through once the row exists");
        assert!(in_flight.has_changed().unwrap());

        // A start that comes in after the stop is not cancelled by it.
        let later = container.watch_session_stops(session.id);
        assert!(!later.has_changed().unwrap());

        // Settled starts leave nothing behind.
        drop((in_flight, later));
        let _other = container.watch_session_stops(Uuid::new_v4());
        assert_eq!(container.session_stop_signals.lock().unwrap().len(), 1);
    }

    /// Container over an in-memory DB. Built by hand rather than with `new()`
    /// so the background workspace cleanup never runs against real worktrees.
    async fn queue_test_container() -> (LocalContainerService, Session, Workspace) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let workspace = Workspace::create(
            &pool,
            &db::models::workspace::CreateWorkspace {
                branch: "vk/queue".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: Some(BaseCodingAgent::ClaudeCode.to_string()),
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        (container_on(pool), session, workspace)
    }

    /// The container over `pool`, built by hand rather than with `new()` so
    /// the background workspace cleanup never runs against real worktrees.
    /// Notifications are off.
    pub(super) fn container_on(pool: sqlx::SqlitePool) -> LocalContainerService {
        let db = DBService { pool: pool.clone() };
        let mut config = Config::default();
        config.notifications.sound_enabled = false;
        config.notifications.push_enabled = false;
        let config = Arc::new(RwLock::new(config));
        LocalContainerService {
            events: EventService::new(db.clone(), Arc::new(MsgStore::new()), Default::default()),
            workspace_manager: WorkspaceManager::new(db.clone()),
            db,
            child_store: Default::default(),
            cancellation_tokens: Default::default(),
            subagent_handles: Default::default(),
            msg_stores: Default::default(),
            db_stream_handles: Default::default(),
            forwarder_handles: Default::default(),
            normalizer_handles: Default::default(),
            exit_monitor_handles: Default::default(),
            output_pipeline: Default::default(),
            session_finalization: Default::default(),
            deferred_finalizations: Default::default(),
            workspace_touch_times: Default::default(),
            container_locks: Default::default(),
            session_start_locks: Default::default(),
            session_stop_signals: Default::default(),
            notification_service: NotificationService::new(config.clone(), pool.clone(), None),
            config,
            git: GitService::new(),
            file_service: FileService::new(pool).unwrap(),
            approvals: Approvals::new(),
            queued_message_service: QueuedMessageService::new(),
            remote_client: None,
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    async fn retry_merge(container: &LocalContainerService, workspace: &Workspace, fresh: bool) {
        let run = VibeRun::find_by_workspace_id(&container.db.pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        let generation = if fresh {
            assert!(
                VibeRun::retry(&container.db.pool, &run, None)
                    .await
                    .unwrap()
            );
            run.generation + 1
        } else {
            run.generation
        };
        container
            .vibe_retry_merge(workspace, generation, fresh)
            .await
            .unwrap();
    }

    /// A workspace whose branch adds `<name>.txt` on top of `main`.
    async fn task_workspace(
        container: &LocalContainerService,
        repo: &Repo,
        root: &Path,
        name: &str,
    ) -> Workspace {
        let pool = &container.db.pool;
        let create = db::models::workspace::CreateWorkspace {
            branch: format!("vk/{name}"),
            name: None,
        };
        let workspace = Workspace::create(pool, &create, Uuid::new_v4())
            .await
            .unwrap();
        WorkspaceRepo::create_many(
            pool,
            workspace.id,
            &[db::models::workspace_repo::CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: "main".into(),
            }],
        )
        .await
        .unwrap();
        Workspace::update_container_ref(pool, workspace.id, &root.join(name).to_string_lossy())
            .await
            .unwrap();
        let workspace = Workspace::find_by_id(pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        let worktree = PathBuf::from(container.ensure_container_exists(&workspace).await.unwrap())
            .join(&repo.name);
        std::fs::write(worktree.join(format!("{name}.txt")), name).unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-m", name]);
        workspace
    }

    /// Approves landing together used to merge into the same checkout at
    /// once, and the loser hit `.git/index.lock` and was blocked. Now the
    /// later merge waits, rebases onto the earlier one and lands as well,
    /// while a lock on another checkout holds nobody up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vibe_merges_into_one_checkout_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        git(dir.path(), &["init", "-b", "main", "repo"]);
        git(&repo_path, &["commit", "--allow-empty", "-m", "init"]);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, &repo_path, "repo")
            .await
            .unwrap();
        let container = Arc::new(container_on(pool));
        let merge = |workspace: Workspace| {
            let container = container.clone();
            tokio::spawn(async move {
                let repos = WorkspaceRepo::find_repos_with_target_branch_for_workspace(
                    &container.db.pool,
                    workspace.id,
                )
                .await
                .unwrap();
                let run = VibeRun::get_or_create(&container.db.pool, workspace.id, Uuid::new_v4())
                    .await
                    .unwrap();
                assert!(
                    VibeRun::begin_merge(&container.db.pool, &run, 0)
                        .await
                        .unwrap()
                );
                container
                    .vibe_perform_merge(&workspace, &repos, run.generation)
                    .await
                    .unwrap()
            })
        };

        let a = task_workspace(&container, &repo, dir.path(), "a").await;
        let b = task_workspace(&container, &repo, dir.path(), "b").await;
        let (a, b) = tokio::join!(merge(a), merge(b));
        assert_eq!(a.unwrap().0, MergeOutcome::Success);
        assert_eq!(b.unwrap().0, MergeOutcome::Success);

        let c = task_workspace(&container, &repo, dir.path(), "c").await;
        git(dir.path(), &["init", "-b", "main", "other"]);
        let _other_repo = lock_repo_checkout(&dir.path().join("other")).await;
        // Through a worktree of the repo: still the same lock.
        git(&repo_path, &["worktree", "add", "-b", "side", "../side"]);
        let held = lock_repo_checkout(&dir.path().join("side")).await;
        let c = merge(c);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!c.is_finished(), "merge must wait for the checkout");
        drop(held);
        let c = tokio::time::timeout(Duration::from_secs(30), c)
            .await
            .expect("merge goes through once the checkout is free");
        assert_eq!(c.unwrap().0, MergeOutcome::Success);

        let tree = std::process::Command::new("git")
            .args(["ls-tree", "--name-only", "main"])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&tree.stdout),
            "a.txt\nb.txt\nc.txt\n"
        );
    }

    /// The 10-23 case: an in-place session keeps uncommitted edits in the
    /// base checkout to a file the approved branch also changes. The merge
    /// waits, naming the checkout and the session, never touches those edits,
    /// and lands with a rebase once their owner commits them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vibe_merge_waits_out_base_wip_and_lands_once_it_is_committed() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        let shared = |edit: Option<(usize, &str)>| {
            let mut lines: Vec<String> = (1..=10).map(|i| format!("line {i}")).collect();
            if let Some((line, text)) = edit {
                lines[line - 1] = text.to_string();
            }
            format!("{}\n", lines.join("\n"))
        };
        git(dir.path(), &["init", "-b", "main", "repo"]);
        std::fs::write(repo_path.join("shared.txt"), shared(None)).unwrap();
        git(&repo_path, &["add", "."]);
        git(&repo_path, &["commit", "-m", "init"]);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, &repo_path, "repo")
            .await
            .unwrap();
        let container = container_on(pool.clone());

        let workspace = task_workspace(&container, &repo, dir.path(), "a").await;
        let worktree = dir.path().join("a").join("repo");
        std::fs::write(
            worktree.join("shared.txt"),
            shared(Some((10, "line 10 feature"))),
        )
        .unwrap();
        git(&worktree, &["commit", "-am", "feature"]);
        std::fs::write(
            repo_path.join("shared.txt"),
            shared(Some((1, "line 1 local"))),
        )
        .unwrap();
        let status = || {
            let out = std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(&repo_path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let wip_status = status();
        assert_eq!(wip_status, " M shared.txt\n");

        // The quick chat that owns the edits, mid-turn in the base checkout.
        let chat = Workspace::create_in_place(
            &pool,
            &db::models::workspace::CreateWorkspace {
                branch: "main".into(),
                name: Some("chat".into()),
            },
            Uuid::new_v4(),
            &repo_path.to_string_lossy(),
            false,
        )
        .await
        .unwrap();
        let session = |workspace_id| {
            let pool = pool.clone();
            async move {
                Session::create(
                    &pool,
                    &CreateSession {
                        executor: Some(BaseCodingAgent::ClaudeCode.to_string()),
                        variant: None,
                        name: None,
                    },
                    Uuid::new_v4(),
                    workspace_id,
                )
                .await
                .unwrap()
            }
        };
        let chat_session = session(chat.id).await;
        let chat_turn = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO execution_processes (id, session_id, run_reason, status) \
             VALUES (?, ?, 'codingagent', 'running')",
        )
        .bind(chat_turn)
        .bind(chat_session.id)
        .execute(&pool)
        .await
        .unwrap();

        let review = session(workspace.id).await;
        VibeRun::get_or_create(&pool, workspace.id, Uuid::new_v4())
            .await
            .unwrap();
        VibeRun::begin_review(&pool, workspace.id, review.id, None)
            .await
            .unwrap();
        let run = || {
            let pool = pool.clone();
            async move {
                VibeRun::find_by_workspace_id(&pool, workspace.id)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };

        // Approve: the merge waits on the busy checkout and polls every minute.
        container
            .vibe_attempt_merge(&workspace, &run().await, 0)
            .await
            .unwrap();
        let waiting = run().await;
        assert_eq!(waiting.phase, "merging");
        let error = waiting.last_error.clone().unwrap();
        assert!(
            error.contains("uncommitted changes: shared.txt")
                && error.contains(&format!(
                    "in-place sessions there: 'chat' session {} (running)",
                    chat_session.id
                )),
            "{error}"
        );
        assert_eq!(
            waiting.merge_retry_at.unwrap() - waiting.merge_wait_since.unwrap(),
            chrono::Duration::minutes(1)
        );
        assert_eq!(status(), wip_status);

        // The turn ends without committing: still waiting, on the same clock.
        sqlx::query("UPDATE execution_processes SET status = 'completed' WHERE id = ?")
            .bind(chat_turn)
            .execute(&pool)
            .await
            .unwrap();
        retry_merge(&container, &workspace, false).await;
        let still = run().await;
        assert_eq!(still.phase, "merging");
        assert_eq!(still.merge_wait_attempts, 2);
        assert_eq!(still.merge_wait_since, waiting.merge_wait_since);
        // It still names whose edits they likely are.
        let error = still.last_error.unwrap();
        assert!(
            error.ends_with(&format!(
                "in-place sessions there: 'chat' session {})",
                chat_session.id
            )),
            "{error}"
        );
        assert_eq!(status(), wip_status);

        // Blocked mid-wait, then re-approved: a new wait, not the old clock.
        VibeRun::set_phase(&pool, workspace.id, "blocked")
            .await
            .unwrap();
        container
            .vibe_attempt_merge(&workspace, &run().await, 0)
            .await
            .unwrap();
        let rewait = run().await;
        assert_eq!(
            (rewait.phase.as_str(), rewait.merge_wait_attempts),
            ("merging", 1)
        );
        assert!(rewait.merge_wait_since > waiting.merge_wait_since);

        // The owner commits: the retry rebases onto it and fast-forwards.
        git(&repo_path, &["commit", "-am", "wip"]);
        retry_merge(&container, &workspace, false).await;
        let done = run().await;
        assert_eq!(done.phase, "done");
        assert!(done.last_error.is_none() && done.merge_retry_at.is_none());
        assert_eq!(status(), "");
        let merged = std::fs::read_to_string(repo_path.join("shared.txt")).unwrap();
        assert_eq!(
            merged,
            shared(Some((1, "line 1 local"))).replace("line 10\n", "line 10 feature\n")
        );
    }

    /// A run blocked after spending its merge budget merges on a manual retry
    /// once the blocker is gone, with the budget started over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manual_retry_merges_a_blocked_run_with_a_fresh_budget() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        git(dir.path(), &["init", "-b", "main", "repo"]);
        git(&repo_path, &["commit", "--allow-empty", "-m", "init"]);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, &repo_path, "repo")
            .await
            .unwrap();
        let container = container_on(pool.clone());
        let workspace = task_workspace(&container, &repo, dir.path(), "a").await;
        let review = Session::create(
            &pool,
            &CreateSession {
                executor: Some(BaseCodingAgent::ClaudeCode.to_string()),
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        VibeRun::get_or_create(&pool, workspace.id, Uuid::new_v4())
            .await
            .unwrap();
        VibeRun::begin_review(&pool, workspace.id, review.id, None)
            .await
            .unwrap();
        VibeRun::set_merge_retries(&pool, workspace.id, 1, 3)
            .await
            .unwrap();
        VibeRun::record_merge_failure(
            &pool,
            workspace.id,
            1,
            "blocked",
            "repo: 'main' checkout has uncommitted changes: a.txt",
            None,
        )
        .await
        .unwrap();
        let phase = || {
            let pool = pool.clone();
            async move {
                VibeRun::find_by_workspace_id(&pool, workspace.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .phase
            }
        };

        // A scheduled retry only continues a waiting merge.
        retry_merge(&container, &workspace, false).await;
        assert_eq!(phase().await, "blocked");

        retry_merge(&container, &workspace, true).await;

        let run = VibeRun::find_by_workspace_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.phase, "done");
        assert_eq!(run.merge_retries, 0);
        assert!(run.last_error.is_none());
    }

    /// A finished turn of a vibe run is reported to the automation worker with
    /// what the agent said, and kept on the run until a step answers it. The
    /// server takes no step of its own; turns that are not the run's (another
    /// session during review, anything once merged) report nothing.
    #[tokio::test]
    async fn a_vibe_turn_is_reported_for_the_worker_to_decide() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let container = container_on(pool.clone());
        let workspace_id = Uuid::new_v4();
        let task_id = Uuid::new_v4();
        sqlx::query("INSERT INTO workspaces (id, branch, task_id) VALUES (?, 'vk/test', ?)")
            .bind(workspace_id)
            .bind(task_id)
            .execute(&pool)
            .await
            .unwrap();
        let session = |name: &'static str| {
            let pool = pool.clone();
            async move {
                let id = Uuid::new_v4();
                sqlx::query("INSERT INTO sessions (id, workspace_id, name) VALUES (?, ?, ?)")
                    .bind(id)
                    .bind(workspace_id)
                    .bind(name)
                    .execute(&pool)
                    .await
                    .unwrap();
                id
            }
        };
        let (coding, review) = (session("coding").await, session("review").await);
        let finish = |session_id: Uuid, run_reason: &'static str, status: &'static str| {
            let pool = pool.clone();
            async move {
                let id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO execution_processes (id, session_id, run_reason, status) \
                     VALUES (?, ?, ?, ?)",
                )
                .bind(id)
                .bind(session_id)
                .bind(run_reason)
                .bind(status)
                .execute(&pool)
                .await
                .unwrap();
                ExecutionProcess::load_context(&pool, id).await.unwrap()
            }
        };
        let run = || {
            let pool = pool.clone();
            async move {
                VibeRun::find_by_workspace_id(&pool, workspace_id)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        VibeRun::get_or_create(&pool, workspace_id, task_id)
            .await
            .unwrap();
        VibeRun::set_last_result(&pool, workspace_id, Some("continue"))
            .await
            .unwrap();

        let ended = finish(coding, "codingagent", "completed").await;
        container.vibe_on_finalize(&ended).await;
        let reported = run().await;
        // The coding turns stay as they were: counting is the step's business.
        assert_eq!(
            (reported.phase.as_str(), reported.coding_turns),
            ("coding", 0)
        );
        assert_eq!(reported.last_result, None);
        let event = reported.pending.unwrap().0;
        assert_eq!(event["kind"], "vibe.turn_ended");
        assert_eq!(event["role"], "coding");
        assert_eq!(event["result"], "continue");
        assert_eq!(event["status"], "completed");
        assert_eq!(event["run_reason"], "codingagent");
        assert_eq!(event["session_id"], coding.to_string());
        assert_eq!(
            event["execution_id"],
            ended.execution_process.id.to_string()
        );
        // Nobody prompted the first turn.
        assert!(event["prompt"].is_null());

        // A turn the worker's plan review started says so, once.
        VibeRun::set_last_prompt(&pool, workspace_id, Some("plan_review"))
            .await
            .unwrap();
        VibeRun::set_last_result(&pool, workspace_id, Some("done"))
            .await
            .unwrap();
        container
            .vibe_on_finalize(&finish(coding, "codingagent", "completed").await)
            .await;
        let checked = run().await;
        let event = checked.pending.unwrap().0;
        assert_eq!(
            (&event["result"], &event["prompt"]),
            (
                &serde_json::json!("done"),
                &serde_json::json!("plan_review")
            )
        );
        assert_eq!(checked.last_prompt, None);

        let failed = finish(coding, "cleanupscript", "failed").await;
        container.vibe_on_finalize(&failed).await;
        let event = run().await.pending.unwrap().0;
        assert_eq!(event["kind"], "vibe.cleanup_failed");
        assert_eq!(event["result"], "none");

        // Under review only the review session's turns are the run's.
        VibeRun::begin_review(&pool, workspace_id, review, None)
            .await
            .unwrap();
        container
            .vibe_on_finalize(&finish(coding, "codingagent", "completed").await)
            .await;
        assert!(run().await.pending.is_none());
        VibeRun::set_last_result(&pool, workspace_id, Some("approve"))
            .await
            .unwrap();
        container
            .vibe_on_finalize(&finish(review, "codingagent", "completed").await)
            .await;
        let event = run().await.pending.unwrap().0;
        assert_eq!(
            (&event["role"], &event["result"]),
            (&serde_json::json!("review"), &serde_json::json!("approve"))
        );
        assert_eq!(event["phase"], "review");

        // Once merged, no turn is the run's (the PR draft agent's included).
        VibeRun::finish_merge(&pool, workspace_id, run().await.generation)
            .await
            .unwrap();
        let answered = run().await;
        VibeRun::take_pending(
            &pool,
            workspace_id,
            answered.generation,
            "done",
            answered.pending_id(),
        )
        .await
        .unwrap();
        for session_id in [coding, review] {
            container
                .vibe_on_finalize(&finish(session_id, "codingagent", "completed").await)
                .await;
        }
        assert!(run().await.pending.is_none());
    }

    /// "Review and create PR" merges into the target it confirmed when its
    /// review began, and reports the merge to the automation worker, which
    /// goes on to the push and the PR. A failed merge is reported too, and the
    /// run waits on it (no block, no prompt: those are the worker's steps).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_approved_review_and_create_pr_run_merges_into_its_confirmed_target() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        git(dir.path(), &["init", "-b", "main", "repo"]);
        git(&repo_path, &["commit", "--allow-empty", "-m", "init"]);
        git(&repo_path, &["branch", "integration"]);
        git(&repo_path, &["remote", "add", "origin", "."]);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, &repo_path, "repo")
            .await
            .unwrap();
        let container = container_on(pool.clone());
        let workspace = task_workspace(&container, &repo, dir.path(), "a").await;
        let review = Session::create(
            &pool,
            &CreateSession {
                executor: Some(BaseCodingAgent::ClaudeCode.to_string()),
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        VibeRun::get_or_create(&pool, workspace.id, Uuid::new_v4())
            .await
            .unwrap();
        let run = || {
            let pool = pool.clone();
            async move {
                VibeRun::find_by_workspace_id(&pool, workspace.id)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let merged_files = || {
            let tree = std::process::Command::new("git")
                .args(["ls-tree", "--name-only", "main"])
                .current_dir(&repo_path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&tree.stdout).into_owned()
        };

        let pr = PrRequest {
            executor_config: Some(ExecutorConfig::new(BaseCodingAgent::ClaudeCode)),
            bases: vec![db::models::vibe_run::PrBase {
                repo_id: repo.id,
                base_branch: "integration".into(),
                target_branch: "main".into(),
                unchanged: false,
            }],
        };
        VibeRun::begin_review(&pool, workspace.id, review.id, Some(&pr))
            .await
            .unwrap();
        WorkspaceRepo::update_target_branch(&pool, workspace.id, repo.id, "integration")
            .await
            .unwrap();
        container
            .vibe_attempt_merge(&workspace, &run().await, 0)
            .await
            .unwrap();
        let failed = run().await;
        assert_eq!(failed.phase, "merging");
        assert!(failed.last_error.unwrap().contains("merge target changed"));
        let reported = failed.pending.unwrap().0;
        assert_eq!(
            (&reported["kind"], &reported["outcome"]),
            (
                &serde_json::json!("vibe.merge_result"),
                &serde_json::json!("failed")
            )
        );
        assert!(!merged_files().contains("a.txt"));
        WorkspaceRepo::update_target_branch(&pool, workspace.id, repo.id, "main")
            .await
            .unwrap();
        retry_merge(&container, &workspace, true).await;

        let merged = run().await;
        assert_eq!(merged_files(), "a.txt\n");
        assert_eq!(merged.phase, "done");
        assert!(merged.pr_requested && merged.last_error.is_none());
        let reported = merged.pending.unwrap().0;
        assert_eq!(
            (&reported["outcome"], &reported["pr_requested"]),
            (&serde_json::json!("merged"), &serde_json::json!(true))
        );

        // More work, then a plain review: approved, merged, and that is all.
        let worktree = dir.path().join("a").join("repo");
        std::fs::write(worktree.join("b.txt"), "b").unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-m", "b"]);
        VibeRun::begin_review(&pool, workspace.id, review.id, None)
            .await
            .unwrap();
        container
            .vibe_attempt_merge(&workspace, &run().await, 0)
            .await
            .unwrap();

        let done = run().await;
        assert_eq!(merged_files(), "a.txt\nb.txt\n");
        assert_eq!(done.phase, "done");
        assert!(!done.pr_requested);
        assert_eq!(
            done.pending.unwrap().0["pr_requested"],
            serde_json::json!(false)
        );
    }

    #[tokio::test]
    async fn vibe_stale_manual_retry_leaves_a_new_unapproved_review_alone() {
        for wait_for_checkout in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let repo_path = dir.path().join("repo");
            git(dir.path(), &["init", "-b", "main", "repo"]);
            git(
                &repo_path,
                &["commit", "--allow-empty", "-m", "Synthetic initial work"],
            );
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
            let repo = Repo::find_or_create(&pool, &repo_path, "repo")
                .await
                .unwrap();
            let container = container_on(pool.clone());
            let workspace = task_workspace(&container, &repo, dir.path(), "example").await;
            let mut reviews = Vec::new();
            for _ in 0..2 {
                reviews.push(
                    Session::create(
                        &pool,
                        &CreateSession {
                            executor: None,
                            variant: None,
                            name: None,
                        },
                        Uuid::new_v4(),
                        workspace.id,
                    )
                    .await
                    .unwrap(),
                );
            }
            VibeRun::get_or_create(&pool, workspace.id, Uuid::new_v4())
                .await
                .unwrap();
            VibeRun::begin_review(&pool, workspace.id, reviews[0].id, None)
                .await
                .unwrap();
            let approved = VibeRun::find_by_workspace_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap();
            VibeRun::record_merge_failure(
                &pool,
                workspace.id,
                approved.generation,
                "blocked",
                "synthetic merge failure",
                None,
            )
            .await
            .unwrap();
            let blocked = VibeRun::find_by_workspace_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap();
            assert!(VibeRun::retry(&pool, &blocked, None).await.unwrap());
            let claimed_generation = blocked.generation + 1;
            let pending = if wait_for_checkout {
                let checkout = lock_repo_checkout(&repo_path).await;
                // Detect begin_merge after the worker has loaded the old generation.
                sqlx::query("UPDATE vibe_runs SET updated_at = '2000-01-01 00:00:00.000' WHERE workspace_id = ?")
                    .bind(workspace.id)
                    .execute(&pool)
                    .await
                    .unwrap();
                let worker = {
                    let container = container.clone();
                    let workspace = workspace.clone();
                    tokio::spawn(async move {
                        container
                            .vibe_retry_merge(&workspace, claimed_generation, true)
                            .await
                    })
                };
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let run = VibeRun::find_by_workspace_id(&pool, workspace.id)
                            .await
                            .unwrap()
                            .unwrap();
                        if run.updated_at.timestamp() > 946684800 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("old merge entered before the new review");
                assert!(!worker.is_finished(), "merge must wait for the checkout");
                Some((checkout, worker))
            } else {
                None
            };
            // A new review must be allowed to supersede a queued merge.
            tokio::time::timeout(
                Duration::from_secs(5),
                VibeRun::begin_review(&pool, workspace.id, reviews[1].id, None),
            )
            .await
            .unwrap()
            .unwrap();
            if let Some((checkout, worker)) = pending {
                drop(checkout);
                tokio::time::timeout(Duration::from_secs(5), worker)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            } else {
                container
                    .vibe_retry_merge(&workspace, claimed_generation, true)
                    .await
                    .unwrap();
            }
            let current = VibeRun::find_by_workspace_id(&pool, workspace.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.phase, "review");
            assert_eq!(current.review_session_id, Some(reviews[1].id));
            assert_eq!(current.generation, claimed_generation + 1);
            assert!(current.last_error.is_none());
            assert!(
                Merge::find_by_workspace_id(&pool, workspace.id)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let files = std::process::Command::new("git")
                .args(["ls-tree", "--name-only", "main"])
                .current_dir(&repo_path)
                .output()
                .unwrap();
            assert!(files.stdout.is_empty());
        }
    }

    #[tokio::test]
    async fn vibe_merge_uses_its_confirmed_target_after_the_workspace_target_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        git(dir.path(), &["init", "-b", "main", "repo"]);
        git(
            &repo_path,
            &["commit", "--allow-empty", "-m", "Synthetic initial work"],
        );
        for branch in ["integration", "other"] {
            git(&repo_path, &["branch", branch]);
        }
        git(&repo_path, &["remote", "add", "origin", "."]);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, &repo_path, "repo")
            .await
            .unwrap();
        let container = container_on(pool.clone());
        let workspace = task_workspace(&container, &repo, dir.path(), "example").await;
        let bases = services::services::vibe_pr_bases::resolve(
            &pool,
            &container.git,
            &workspace,
            Some(&[db::models::vibe_run::PrBaseSelection {
                repo_id: repo.id,
                base_branch: "integration".into(),
            }]),
            None,
            false,
        )
        .await
        .unwrap();
        let repos = services::services::vibe_pr_bases::confirmed_merge_repos(
            &pool,
            &container.git,
            &workspace,
            &bases,
        )
        .await
        .unwrap();
        WorkspaceRepo::update_target_branch(&pool, workspace.id, repo.id, "other")
            .await
            .unwrap();
        let run = VibeRun::get_or_create(&pool, workspace.id, Uuid::new_v4())
            .await
            .unwrap();
        assert!(VibeRun::begin_merge(&pool, &run, 0).await.unwrap());
        assert_eq!(
            container
                .vibe_perform_merge(&workspace, &repos, run.generation)
                .await
                .unwrap()
                .0,
            MergeOutcome::Success
        );
        let files = |branch| {
            std::process::Command::new("git")
                .args(["ls-tree", "--name-only", branch])
                .current_dir(&repo_path)
                .output()
                .unwrap()
                .stdout
        };
        assert_eq!(files("main"), b"example.txt\n");
        assert!(files("other").is_empty());
        let current = WorkspaceRepo::find_by_workspace_and_repo_id(&pool, workspace.id, repo.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.target_branch, "other");
        let merges = Merge::find_by_workspace_and_repo_id(&pool, workspace.id, repo.id)
            .await
            .unwrap();
        assert!(matches!(&merges[0], Merge::Direct(merged) if merged.target_branch_name == "main"));
        // Materialization also must not undo a concurrent user target change.
        WorkspaceRepo::update_target_branch_if_unchanged(
            &pool,
            workspace.id,
            repo.id,
            "origin/main",
            "main",
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceRepo::find_by_workspace_and_repo_id(&pool, workspace.id, repo.id)
                .await
                .unwrap()
                .unwrap()
                .target_branch,
            "other"
        );
        WorkspaceRepo::update_target_branch(&pool, workspace.id, repo.id, "origin/main")
            .await
            .unwrap();
        WorkspaceRepo::update_target_branch_if_unchanged(
            &pool,
            workspace.id,
            repo.id,
            "origin/main",
            "main",
        )
        .await
        .unwrap();
        assert_eq!(
            WorkspaceRepo::find_by_workspace_and_repo_id(&pool, workspace.id, repo.id)
                .await
                .unwrap()
                .unwrap()
                .target_branch,
            "main"
        );
    }

    /// A follow-up for `agent`; anything but Claude Code fails to start in the
    /// Claude Code test session (executor mismatch, before any process row).
    fn follow_up(message: &str, agent: BaseCodingAgent) -> DraftFollowUpData {
        DraftFollowUpData {
            message: message.into(),
            executor_config: ExecutorConfig::new(agent),
            handoff: false,
            autopilot_policy: false,
        }
    }

    fn finished_turn(
        session: &Session,
        workspace: &Workspace,
        status: ExecutionProcessStatus,
    ) -> ExecutionContext {
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: "turn".into(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                working_dir: None,
                handoff_from: None,
                handoff_session_id: None,
                handoff_user_prompt: None,
            }),
            None,
        );
        let now = Utc::now();
        ExecutionContext {
            execution_process: ExecutionProcess {
                id: Uuid::new_v4(),
                session_id: session.id,
                run_reason: ExecutionProcessRunReason::CodingAgent,
                executor_action: sqlx::types::Json(
                    db::models::execution_process::ExecutorActionField::ExecutorAction(action),
                ),
                status,
                exit_code: None,
                dropped: false,
                started_at: now,
                completed_at: Some(now),
                created_at: now,
                updated_at: now,
            },
            session: session.clone(),
            workspace: workspace.clone(),
            repos: vec![],
        }
    }

    /// Only an agent whose process ends with its turn gets the reminder as a
    /// follow-up turn, once, and never for a slash command or after a turn
    /// that was itself the reminder.
    #[test]
    fn commit_reminder_follow_up_is_due_once_for_agents_that_end_with_the_turn() {
        let configured = "Commit the changes.";
        let reminder = "Commit the changes.\nKeep scratch files out.";
        let status = "\nrepo:\n?? notes.txt\n";
        let due = |agent, prompt: Option<&str>, status: &str| {
            commit_reminder_follow_up(agent, prompt, configured, reminder, status)
        };
        for agent in [
            BaseCodingAgent::Amp,
            BaseCodingAgent::CursorAgent,
            BaseCodingAgent::Droid,
        ] {
            assert_eq!(
                due(agent, Some("Fix the bug"), status).as_deref(),
                Some(format!("{reminder}\n{status}").as_str())
            );
            assert!(due(agent, None, status).is_some());
            assert_eq!(due(agent, Some("Fix the bug"), " \n"), None, "no changes");
            assert_eq!(
                due(agent, Some("/compact now"), status),
                None,
                "slash command"
            );
            let sent = format!("{reminder}\n{status}");
            assert_eq!(
                due(agent, Some(&sent), status),
                None,
                "the reminder is not repeated"
            );
        }
        for agent in [
            BaseCodingAgent::ClaudeCode,
            BaseCodingAgent::Codex,
            BaseCodingAgent::Opencode,
            BaseCodingAgent::OpencodeV2,
            BaseCodingAgent::Pi,
            BaseCodingAgent::ZCode,
            BaseCodingAgent::Antigravity,
            BaseCodingAgent::Gemini,
            BaseCodingAgent::QwenCode,
            BaseCodingAgent::Copilot,
        ] {
            assert_eq!(
                due(agent, Some("Fix the bug"), status),
                None,
                "{agent} carries its own"
            );
        }
    }

    /// The final reply is a report for the user. Neither it nor a slash
    /// command's output (/export, /usage, ...) becomes the commit message; an
    /// agent that cannot draft one gets the default message.
    #[tokio::test]
    async fn chat_summary_never_becomes_the_commit_message() {
        use db::models::{
            coding_agent_turn::CreateCodingAgentTurn, execution_process::CreateExecutionProcess,
        };

        let (container, session, workspace) = queue_test_container().await;
        let pool = &container.db.pool;
        for prompt in [" /export", "/usage weekly", "Fix the bug"] {
            let mut ctx = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed);
            ctx.execution_process = ExecutionProcess::create(
                pool,
                &CreateExecutionProcess {
                    session_id: session.id,
                    executor_action: ctx.execution_process.executor_action().unwrap().clone(),
                    run_reason: ExecutionProcessRunReason::CodingAgent,
                },
                Uuid::new_v4(),
                &[],
            )
            .await
            .unwrap();
            let turn = CreateCodingAgentTurn {
                execution_process_id: ctx.execution_process.id,
                prompt: Some(prompt.into()),
            };
            CodingAgentTurn::create(pool, &turn, Uuid::new_v4())
                .await
                .unwrap();
            CodingAgentTurn::update_agent_session_id(
                pool,
                ctx.execution_process.id,
                "fixture-session",
            )
            .await
            .unwrap();
            CodingAgentTurn::update_summary(
                pool,
                ctx.execution_process.id,
                "Fixed the bug.\n\n## Tests\n- cargo test passed\n\nVIBE_RESULT: done",
            )
            .await
            .unwrap();
            assert_eq!(
                container
                    .get_commit_message(&ctx, Path::new("/fixture"), &[])
                    .await,
                default_agent_commit_message(workspace.id),
                "{prompt}"
            );
        }
    }

    /// Leftover changes are committed in every repository once, with the
    /// default message when the agent drafts none; a quick chat's checkout
    /// and a run that is not a coding turn are left alone.
    #[tokio::test]
    async fn uncommitted_changes_are_committed_once_per_repository() {
        let (container, session, workspace) = queue_test_container().await;
        let root = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(dir)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let mut repos = Vec::new();
        for name in ["first", "second"] {
            let dir = root.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            git(&dir, &["init", "-q"]);
            git(&dir, &["commit", "-q", "--allow-empty", "-m", "base"]);
            std::fs::write(dir.join("change.txt"), name).unwrap();
            repos.push(
                Repo::find_or_create(&container.db.pool, &dir, name)
                    .await
                    .unwrap(),
            );
        }
        let workspace = Workspace {
            container_ref: Some(root.path().to_string_lossy().into()),
            ..workspace
        };
        let context = |workspace: &Workspace, reason| {
            let mut ctx = finished_turn(&session, workspace, ExecutionProcessStatus::Completed);
            ctx.execution_process.run_reason = reason;
            ctx.repos = repos.clone();
            ctx
        };
        let ctx = context(&workspace, ExecutionProcessRunReason::CodingAgent);

        let quick_chat = Workspace {
            in_place: true,
            ..workspace.clone()
        };
        let quick_chat = context(&quick_chat, ExecutionProcessRunReason::CodingAgent);
        assert!(!container.try_commit_changes(&quick_chat).await.unwrap());
        let setup = context(&workspace, ExecutionProcessRunReason::SetupScript);
        assert!(!container.try_commit_changes(&setup).await.unwrap());
        assert_eq!(
            git(&root.path().join("first"), &["status", "--porcelain"]),
            "?? change.txt"
        );

        assert!(container.try_commit_changes(&ctx).await.unwrap());
        for name in ["first", "second"] {
            let dir = root.path().join(name);
            assert_eq!(git(&dir, &["status", "--porcelain"]), "");
            assert_eq!(
                git(&dir, &["log", "-1", "--format=%B"]),
                default_agent_commit_message(workspace.id)
            );
        }
        assert!(!container.try_commit_changes(&ctx).await.unwrap());
    }

    #[tokio::test]
    async fn send_now_during_script_finalization_waits_for_the_original_chain() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let next = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed)
            .execution_process
            .executor_action()
            .unwrap()
            .clone();
        let script = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "true".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::SetupScript,
                working_dir: None,
            }),
            Some(Box::new(next.clone())),
        );
        let record = container
            .create_execution_record(
                &workspace,
                &session,
                &script,
                &ExecutionProcessRunReason::SetupScript,
            )
            .await
            .unwrap();
        // The metadata barrier is ready, but the script's finalizer still
        // owns the chain until it has registered the original coding request.
        let finishing = container.queued_message_service.hold_drain(session.id);
        ExecutionProcess::update_completion(
            &container.db.pool,
            record.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        assert!(
            !ExecutionProcess::has_running_non_dev_server_processes_for_session(
                &container.db.pool,
                session.id,
            )
            .await
            .unwrap()
        );
        let message = container.queued_message_service.enqueue_front(
            session.id,
            follow_up("send now", BaseCodingAgent::ClaudeCode),
        );
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none()
        );
        // The queued-message route must also wait without removing its target.
        assert!(
            container
                .queued_message_service
                .promote_to_front(session.id, message.id)
        );
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none()
        );
        assert!(turn_prompts(&container, session.id).await.is_empty());

        let initial = container
            .create_execution_record(
                &workspace,
                &session,
                &next,
                &ExecutionProcessRunReason::CodingAgent,
            )
            .await
            .unwrap();
        drop(finishing);
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(turn_prompts(&container, session.id).await, ["turn"]);
        ExecutionProcess::update_completion(
            &container.db.pool,
            initial.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        PendingRateLimitResume::upsert(
            &container.db.pool,
            session.id,
            initial.id,
            Utc::now() + chrono::Duration::minutes(5),
            "automatic resume",
        )
        .await
        .unwrap();
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none()
        );
        // Explicit send-now can supersede a scheduled automatic resume.
        assert!(
            container
                .queued_message_service
                .promote_to_front(session.id, message.id)
        );
        PendingRateLimitResume::delete_by_session_id(&container.db.pool, session.id)
            .await
            .unwrap();
        // No real agent is launched: the fixture has no worktree. A failed
        // queued start still records which prompt was attempted, and keeps it.
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .is_err()
        );
        assert_eq!(
            turn_prompts(&container, session.id).await,
            ["turn", "send now"]
        );
        let queued = container.queued_message_service.get_queued(session.id);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, message.id);
        assert!(queued[0].start_error.is_some());
    }

    const MISMATCH: &str = "Executor mismatch";

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_after_metadata_finalization_does_not_reopen_the_followup_barrier() {
        use command_group::AsyncCommandGroup;
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};
        use tokio::process::Command;

        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "true".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::SetupScript,
                working_dir: None,
            }),
            None,
        );
        let record = container
            .create_execution_record(
                &workspace,
                &session,
                &action,
                &ExecutionProcessRunReason::SetupScript,
            )
            .await
            .unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "sleep 60"])
            .group_spawn()
            .unwrap();
        command::kill_process_group(&mut child).await.unwrap();
        container.add_child_to_store(record.id, child).await;
        container
            .session_finalization
            .mark_active(session.id, record.id)
            .await;
        ExecutionProcess::update_completion(
            &container.db.pool,
            record.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        container
            .session_finalization
            .mark_ready(session.id, record.id)
            .await;

        // A stop captured the running row before completion. The monitor has
        // drained metadata, but still retains the child during its tail work.
        container
            .stop_execution(&record, ExecutionProcessStatus::Killed)
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            container.session_finalization.wait_until_ready(session.id),
        )
        .await
        .expect("a late stop reopened the already-finished metadata barrier");
        assert!(!container.has_live_child(record.id).await);
    }

    #[tokio::test]
    async fn stop_wins_over_an_exit_monitor_that_has_already_started() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "true".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::SetupScript,
                working_dir: None,
            }),
            None,
        );
        let record = container
            .create_execution_record(
                &workspace,
                &session,
                &action,
                &ExecutionProcessRunReason::SetupScript,
            )
            .await
            .unwrap();
        container.mark_output_pipeline_ready(record.id).await;

        // The single-connection pool queues the monitor first, then the stop.
        // A separate status read would release the connection before writing,
        // allowing the stop to win and then be overwritten by that stale read.
        let connection = container.db.pool.acquire().await.unwrap();
        let (exit, exited) = tokio::sync::oneshot::channel();
        exit.send(ExecutorExitResult::Success).unwrap();
        let monitor = container.spawn_exit_monitor(&record.id, session.id, Some(exited), None);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !container
                .session_finalization
                .active
                .read()
                .await
                .contains_key(&session.id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tokio::task::yield_now().await;
        let pool = container.db.pool.clone();
        let (queued, waiting) = tokio::sync::oneshot::channel();
        let stop = tokio::spawn(async move {
            queued.send(()).unwrap();
            ExecutionProcess::update_completion(
                &pool,
                record.id,
                ExecutionProcessStatus::Killed,
                None,
            )
            .await
            .unwrap()
        });
        waiting.await.unwrap();
        drop(connection);
        assert_eq!(stop.await.unwrap().status, ExecutionProcessStatus::Killed);
        tokio::time::timeout(Duration::from_secs(10), monitor)
            .await
            .unwrap()
            .unwrap();
        let actual = ExecutionProcess::find_by_id(&container.db.pool, record.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual.status, ExecutionProcessStatus::Killed);
        assert_eq!(actual.exit_code, None);
    }

    /// The failed message is back in front under its own id with the reason,
    /// the rest of the queue follows in order, and nothing was started.
    async fn assert_kept_in_front(
        container: &LocalContainerService,
        session: &Session,
        failed: Uuid,
        rest: Uuid,
        reason: &str,
    ) {
        let queued = container.queued_message_service.get_queued(session.id);
        assert_eq!(
            queued.iter().map(|m| m.id).collect::<Vec<_>>(),
            [failed, rest]
        );
        assert!(
            queued[0]
                .start_error
                .as_deref()
                .is_some_and(|e| e.contains(reason)),
            "{:?}",
            queued[0].start_error
        );
        assert!(queued[1].start_error.is_none());
        assert!(
            ExecutionProcess::find_by_session_id(&container.db.pool, session.id, true)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn deferred_followup_finalizes_after_parallel_setup_unless_a_new_turn_owns_completion() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};
        use services::services::notification::{PushNotifier, set_global_push_notifier};

        struct Notifications(Arc<std::sync::Mutex<Vec<Uuid>>>);
        #[async_trait]
        impl PushNotifier for Notifications {
            async fn send(&self, _: &str, _: &str, workspace_id: Option<Uuid>) {
                if let Some(id) = workspace_id {
                    self.0.lock().unwrap().push(id);
                }
            }
        }
        let notifications = Arc::new(std::sync::Mutex::new(Vec::new()));
        set_global_push_notifier(Arc::new(Notifications(notifications.clone())));

        for scenario in [
            "cancelled",
            "held after start failure",
            "superseded",
            "failed before spawn",
            "monitored failure",
            "failed drain releases last hold",
            "failed start releases last hold",
        ] {
            let (container, session, workspace) = queue_test_container().await;
            container.config.write().await.notifications.push_enabled = true;
            add_test_repo(&container, &workspace).await;
            let _logs = SessionLogDir(session.id);
            let turn = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed);
            let action = turn.execution_process.executor_action().unwrap().clone();
            let script = ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: "true".into(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::SetupScript,
                    working_dir: None,
                }),
                None,
            );
            let setup = container
                .create_execution_record(
                    &workspace,
                    &session,
                    &script,
                    &ExecutionProcessRunReason::SetupScript,
                )
                .await
                .unwrap();
            let record = container
                .create_execution_record(
                    &workspace,
                    &session,
                    &action,
                    &ExecutionProcessRunReason::CodingAgent,
                )
                .await
                .unwrap();
            ExecutionProcess::update_completion(
                &container.db.pool,
                record.id,
                ExecutionProcessStatus::Completed,
                Some(0),
            )
            .await
            .unwrap();
            let ctx = ExecutionProcess::load_context(&container.db.pool, record.id)
                .await
                .unwrap();
            CodingAgentTurn::mark_seen_by_workspace_id(&container.db.pool, workspace.id)
                .await
                .unwrap();
            let queue = &container.queued_message_service;
            let mut queued = queue.enqueue(session.id, follow_up("next", BaseCodingAgent::Codex));
            container
                .finalize_with_queued_followup(&ctx, false, false)
                .await;
            assert!(
                container
                    .deferred_finalizations
                    .read()
                    .await
                    .contains_key(&session.id)
            );
            container
                .resume_deferred_finalization(session.id)
                .await
                .unwrap();
            assert!(
                !notifications.lock().unwrap().contains(&workspace.id),
                "{scenario}: finalized before setup ended"
            );
            if scenario != "held after start failure" {
                queue
                    .cancel_message(session.id, queued.id)
                    .await
                    .unwrap()
                    .unwrap();
            }
            let superseded = matches!(scenario, "superseded" | "monitored failure");
            if superseded {
                let newer = container
                    .create_execution_record(
                        &workspace,
                        &session,
                        &action,
                        &ExecutionProcessRunReason::CodingAgent,
                    )
                    .await
                    .unwrap();
                ExecutionProcess::update_completion(
                    &container.db.pool,
                    newer.id,
                    if scenario == "monitored failure" {
                        ExecutionProcessStatus::Failed
                    } else {
                        ExecutionProcessStatus::Completed
                    },
                    if scenario == "monitored failure" {
                        None
                    } else {
                        Some(0)
                    },
                )
                .await
                .unwrap();
                if scenario == "monitored failure" {
                    container
                        .exit_monitor_handles
                        .write()
                        .await
                        .insert(newer.id, tokio::spawn(async {}));
                }
            }
            if scenario == "failed before spawn" {
                ExecutionProcess::update_completion(
                    &container.db.pool,
                    setup.id,
                    ExecutionProcessStatus::Completed,
                    Some(0),
                )
                .await
                .unwrap();
                queued = queue.enqueue(session.id, follow_up("next", BaseCodingAgent::ClaudeCode));
                assert!(
                    container
                        .drain_queue_if_idle(&session, &workspace)
                        .await
                        .is_err()
                );
                let attempts =
                    ExecutionProcess::find_by_session_id(&container.db.pool, session.id, false)
                        .await
                        .unwrap();
                assert!(
                    attempts
                        .iter()
                        .any(|p| p.run_reason == ExecutionProcessRunReason::CodingAgent
                            && p.status == ExecutionProcessStatus::Failed
                            && p.exit_code.is_none())
                );
            }
            let delayed_drain = scenario.ends_with("releases last hold");
            let hold = delayed_drain.then(|| queue.hold_drain(session.id));
            container.output_pipeline.mark_ready(setup.id).await;
            let (exit, exited) = tokio::sync::oneshot::channel();
            let monitor = container.spawn_exit_monitor(
                &setup.id,
                session.id,
                Some(exited),
                Some(queue.hold_drain(session.id)),
            );
            exit.send(ExecutorExitResult::Success).unwrap();
            tokio::time::timeout(Duration::from_secs(15), monitor)
                .await
                .unwrap()
                .unwrap();
            if delayed_drain {
                assert!(
                    container
                        .deferred_finalizations
                        .read()
                        .await
                        .contains_key(&session.id)
                );
                drop(hold);
                queued = queue.enqueue(session.id, follow_up("next", BaseCodingAgent::Codex));
                let result = if scenario == "failed drain releases last hold" {
                    container.drain_queue_if_idle(&session, &workspace).await
                } else {
                    let message = queue.take_next(session.id).unwrap();
                    container
                        .start_queued_followup(&session, &workspace, message)
                        .await
                };
                assert!(result.is_err());
                assert_eq!(
                    notifications
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|id| **id == workspace.id)
                        .count(),
                    1,
                    "{scenario}: releasing the last hold must resume completion"
                );
            }
            container
                .resume_deferred_finalization(session.id)
                .await
                .unwrap();
            assert!(
                !container
                    .deferred_finalizations
                    .read()
                    .await
                    .contains_key(&session.id)
            );
            assert_eq!(
                notifications
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|id| **id == workspace.id)
                    .count(),
                usize::from(!superseded),
                "{scenario}: completion must be delivered exactly once"
            );
            let turn = CodingAgentTurn::find_by_execution_process_id(&container.db.pool, record.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                turn.seen, superseded,
                "{scenario}: terminal turn becomes unread"
            );
            if matches!(scenario, "held after start failure" | "failed before spawn")
                || delayed_drain
            {
                let remaining = queue.get_queued(session.id);
                assert_eq!(remaining[0].id, queued.id);
                assert!(remaining[0].start_error.as_deref().unwrap().contains(
                    if scenario == "failed before spawn" {
                        "Container ref not found"
                    } else {
                        MISMATCH
                    }
                ));
            }
        }
    }

    #[tokio::test]
    async fn queue_drain_start_failure_keeps_the_message_and_the_queue() {
        let (container, session, workspace) = queue_test_container().await;
        let queue = &container.queued_message_service;
        let a = queue.enqueue(session.id, follow_up("a", BaseCodingAgent::Codex));
        let b = queue.enqueue(session.id, follow_up("b", BaseCodingAgent::ClaudeCode));
        let turn = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed);

        container
            .finalize_with_queued_followup(&turn, false, false)
            .await;
        assert_kept_in_front(&container, &session, a.id, b.id, MISMATCH).await;

        // The next finished turn doesn't retry it, or run `b` ahead of it.
        container
            .finalize_with_queued_followup(&turn, false, false)
            .await;
        assert_kept_in_front(&container, &session, a.id, b.id, MISMATCH).await;
    }

    #[tokio::test]
    async fn steer_exit_start_failure_keeps_the_queue_through_the_kill() {
        let (container, session, workspace) = queue_test_container().await;
        let queue = &container.queued_message_service;
        let b = queue.enqueue(session.id, follow_up("b", BaseCodingAgent::ClaudeCode));
        let a = queue.enqueue_front(session.id, follow_up("a", BaseCodingAgent::Codex));
        assert!(queue.mark_steering(session.id, a.id));
        let killed = finished_turn(&session, &workspace, ExecutionProcessStatus::Killed);

        container
            .handle_execution_post_completion(&killed, None)
            .await
            .unwrap();
        assert!(!queue.is_steering(session.id));
        assert_kept_in_front(&container, &session, a.id, b.id, MISMATCH).await;

        // A plain stop still discards the queue.
        container
            .handle_execution_post_completion(&killed, None)
            .await
            .unwrap();
        assert!(!queue.has_queued(session.id));
    }

    /// Coding-agent turns of the session, oldest first: process id + request.
    async fn coding_requests(
        container: &LocalContainerService,
        session_id: Uuid,
    ) -> Vec<(Uuid, ExecutorActionType)> {
        ExecutionProcess::find_by_session_id(&container.db.pool, session_id, false)
            .await
            .unwrap()
            .iter()
            .filter(|process| process.run_reason == ExecutionProcessRunReason::CodingAgent)
            .map(|process| (process.id, process.executor_action().unwrap().typ().clone()))
            .collect()
    }

    /// The handoff `request` must be: from `from`'s native session `native`.
    fn assert_handoff(request: &ExecutorActionType, from: BaseCodingAgent, native: &str) {
        let ExecutorActionType::CodingAgentInitialRequest(handoff) = request else {
            panic!("expected a handoff, got {request:?}");
        };
        assert_eq!(handoff.handoff_from, Some(from), "{handoff:?}");
        assert_eq!(handoff.handoff_session_id.as_deref(), Some(native));
    }

    /// A Codex session mid-turn: its running turn has native session
    /// `codex-thread`. Returns the session (its executor now Codex) and turn.
    async fn codex_mid_turn(
        container: &LocalContainerService,
        workspace: &Workspace,
        session: &Session,
    ) -> (Session, ExecutionProcess) {
        agent_mid_turn(
            container,
            workspace,
            session,
            ExecutorConfig::new(BaseCodingAgent::Codex),
            "codex-thread",
        )
        .await
    }

    async fn agent_mid_turn(
        container: &LocalContainerService,
        workspace: &Workspace,
        session: &Session,
        config: ExecutorConfig,
        native: &str,
    ) -> (Session, ExecutionProcess) {
        let pool = &container.db.pool;
        Session::update_executor(pool, session.id, &config.executor.to_string())
            .await
            .unwrap();
        let session = Session::find_by_id(pool, session.id)
            .await
            .unwrap()
            .unwrap();
        let codex = container
            .create_execution_record(
                workspace,
                &session,
                &ExecutorAction::new(
                    ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                        prompt: "synthetic work".into(),
                        executor_config: config,
                        working_dir: None,
                        handoff_from: None,
                        handoff_session_id: None,
                        handoff_user_prompt: None,
                    }),
                    None,
                ),
                &ExecutionProcessRunReason::CodingAgent,
            )
            .await
            .unwrap();
        CodingAgentTurn::update_agent_session_id(pool, codex.id, native)
            .await
            .unwrap();
        (session, codex)
    }

    type AutopilotProbe = (
        ExecutorConfig,
        tokio::sync::oneshot::Sender<anyhow::Result<ExecutorConfig>>,
    );
    pub(super) static AUTOPILOT_PROBES: std::sync::LazyLock<
        std::sync::Mutex<HashMap<Uuid, tokio::sync::mpsc::UnboundedSender<AutopilotProbe>>>,
    > = std::sync::LazyLock::new(Default::default);

    async fn autopilot_queue_fixture()
    -> (LocalContainerService, Session, Workspace, ExecutionProcess) {
        let (container, session, mut workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        sqlx::query("UPDATE workspaces SET autopilot=1 WHERE id=?")
            .bind(workspace.id)
            .execute(&container.db.pool)
            .await
            .unwrap();
        workspace.autopilot = true;
        let mut config = ExecutorConfig::new(BaseCodingAgent::OpencodeV2);
        config.permission_policy = Some(executors::model_selector::PermissionPolicy::Supervised);
        let (session, turn) = agent_mid_turn(
            &container,
            &workspace,
            &session,
            config,
            "synthetic-opencode",
        )
        .await;
        (container, session, workspace, turn)
    }

    fn automatic(message: &str) -> DraftFollowUpData {
        DraftFollowUpData {
            autopilot_policy: true,
            ..follow_up(message, BaseCodingAgent::OpencodeV2)
        }
    }

    #[tokio::test]
    async fn failed_autopilot_lookup_is_retried_without_losing_the_prompt() {
        let (container, session, workspace, running) = autopilot_queue_fixture().await;
        let _logs = SessionLogDir(session.id);
        ExecutionProcess::update_completion(
            &container.db.pool,
            running.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let queue = &container.queued_message_service;
        let queued = queue.enqueue(session.id, automatic("retry this"));
        let (probe, mut probes) = tokio::sync::mpsc::unbounded_channel();
        AUTOPILOT_PROBES.lock().unwrap().insert(session.id, probe);
        let failed_probe = async {
            let (_, reply) = probes.recv().await.unwrap();
            reply.send(Err(anyhow!("temporary usage failure"))).unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                container.drain_queue_if_idle(&session, &workspace),
                failed_probe
            )
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert_eq!(queue.ready_front(session.id).unwrap().id, queued.id);
        assert_eq!(coding_requests(&container, session.id).await.len(), 1);

        let recovered_probe = async {
            let (live, reply) = probes.recv().await.unwrap();
            reply.send(Ok(live)).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(container.retry_autopilot_queue(), recovered_probe).0
        })
        .await
        .unwrap()
        .unwrap();
        AUTOPILOT_PROBES.lock().unwrap().remove(&session.id);
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 2);
        let ExecutorActionType::CodingAgentFollowUpRequest(followup) = &requests[1].1 else {
            panic!("expected the retried follow-up");
        };
        assert_eq!(followup.prompt, "retry this");
    }

    #[tokio::test]
    async fn autopilot_queue_recovers_on_next_turn_and_resolves_queued_messages_in_order() {
        let (container, session, workspace, running) = autopilot_queue_fixture().await;
        let _logs = SessionLogDir(session.id);
        let pool = &container.db.pool;
        let queue = &container.queued_message_service;
        let (probe, mut probes) = tokio::sync::mpsc::unbounded_channel();
        AUTOPILOT_PROBES.lock().unwrap().insert(session.id, probe);
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none()
        );
        let first = queue.enqueue(session.id, automatic("first automatic prompt"));
        let second = queue.enqueue(session.id, automatic("second automatic prompt"));
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            probes.try_recv().is_err(),
            "a busy session does not probe or interrupt"
        );
        ExecutionProcess::update_completion(
            pool,
            running.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();

        let managed = async {
            let (mut live, select) = probes.recv().await.unwrap();
            assert_eq!(live.executor, BaseCodingAgent::OpencodeV2);
            assert_eq!(
                live.permission_policy,
                Some(executors::model_selector::PermissionPolicy::Supervised)
            );
            live.executor = BaseCodingAgent::Codex;
            live.model_id = Some("gpt-5.6-sol-fast".into());
            select.send(Ok(live)).unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(container.drain_queue_if_idle(&session, &workspace), managed)
        })
        .await
        .unwrap();
        assert!(
            result.is_err(),
            "no worktree is available to launch a real agent"
        );
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 2);
        assert_handoff(
            &requests[1].1,
            BaseCodingAgent::OpencodeV2,
            "synthetic-opencode",
        );
        let ExecutorActionType::CodingAgentInitialRequest(handoff) = &requests[1].1 else {
            unreachable!()
        };
        assert_eq!(
            handoff.executor_config.model_id.as_deref(),
            Some("gpt-5.6-sol-fast")
        );
        CodingAgentTurn::update_agent_session_id(pool, requests[1].0, "synthetic-codex")
            .await
            .unwrap();
        queue.cancel_message(session.id, first.id).await.unwrap();
        let managed = async {
            let (live, select) = probes.recv().await.unwrap();
            assert_eq!(live, handoff.executor_config);
            select.send(Ok(live)).unwrap();
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(container.drain_queue_if_idle(&session, &workspace), managed)
        })
        .await
        .unwrap();
        AUTOPILOT_PROBES.lock().unwrap().remove(&session.id);
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 3);
        let ExecutorActionType::CodingAgentFollowUpRequest(followup) = &requests[2].1 else {
            panic!("expected a Codex continuation");
        };
        assert_eq!(followup.session_id, "synthetic-codex");
        assert_eq!(followup.prompt, second.data.message);
    }

    #[tokio::test]
    async fn pausing_autopilot_during_policy_keeps_the_prompt_runnable() {
        let (container, session, workspace, running) = autopilot_queue_fixture().await;
        let _logs = SessionLogDir(session.id);
        let pool = &container.db.pool;
        ExecutionProcess::update_completion(
            pool,
            running.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let queue = &container.queued_message_service;
        let queued = queue.enqueue(session.id, automatic("pause during selection"));
        let (probe, mut probes) = tokio::sync::mpsc::unbounded_channel();
        AUTOPILOT_PROBES.lock().unwrap().insert(session.id, probe);
        let pause = async {
            let (live, select) = probes.recv().await.unwrap();
            Workspace::set_archived(pool, workspace.id, true)
                .await
                .unwrap();
            select.send(Ok(live)).unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(container.drain_queue_if_idle(&session, &workspace), pause)
        })
        .await
        .unwrap();
        AUTOPILOT_PROBES.lock().unwrap().remove(&session.id);
        assert!(result.is_err());
        assert_eq!(queue.ready_front(session.id).unwrap().id, queued.id);
        assert_eq!(coding_requests(&container, session.id).await.len(), 1);
    }

    #[tokio::test]
    async fn cancelling_an_autopilot_prompt_during_policy_does_not_start_it() {
        for stop_session in [false, true] {
            let (container, session, workspace, running) = autopilot_queue_fixture().await;
            let _logs = SessionLogDir(session.id);
            ExecutionProcess::update_completion(
                &container.db.pool,
                running.id,
                ExecutionProcessStatus::Completed,
                Some(0),
            )
            .await
            .unwrap();
            let queue = &container.queued_message_service;
            let queued = queue.enqueue(session.id, automatic("cancel this"));
            let (probe, mut probes) = tokio::sync::mpsc::unbounded_channel();
            AUTOPILOT_PROBES.lock().unwrap().insert(session.id, probe);
            let cancel = async {
                let (live, select) = probes.recv().await.unwrap();
                assert_eq!(queue.get_queued(session.id)[0].id, queued.id);
                if stop_session {
                    let _hold = queue.hold_drain(session.id);
                    container.signal_session_stops(session.id);
                    container.cancel_session_starts(session.id).await;
                    queue.clear_queue(session.id).await.unwrap();
                    assert!(select.send(Ok(live)).is_err(), "stop aborted policy lookup");
                } else {
                    assert!(
                        queue
                            .cancel_message(session.id, queued.id)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    select.send(Ok(live)).unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(container.drain_queue_if_idle(&session, &workspace), cancel)
            })
            .await
            .unwrap();
            AUTOPILOT_PROBES.lock().unwrap().remove(&session.id);
            assert!(result.unwrap().is_none());
            assert!(!queue.has_queued(session.id));
            assert_eq!(coding_requests(&container, session.id).await.len(), 1);
        }
    }

    /// A message whose sender picked another agent (a handoff reservation).
    fn reserved(message: &str, agent: BaseCodingAgent) -> DraftFollowUpData {
        DraftFollowUpData {
            handoff: true,
            ..follow_up(message, agent)
        }
    }

    fn opus(message: &str) -> DraftFollowUpData {
        let mut data = reserved(message, BaseCodingAgent::ClaudeCode);
        data.executor_config.model_id = Some("claude-opus-5-5".into());
        data
    }

    /// A message an agent queued keeps its sender on the execution it starts,
    /// so Autopilot triage can tell the Autopilot's work from the user's.
    #[tokio::test]
    async fn idle_drain_records_the_agent_that_queued_the_message() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let queue = container.queued_message_service.clone();
        let agent = Uuid::new_v4();
        queue.enqueue_from(
            session.id,
            follow_up("from an agent", BaseCodingAgent::ClaudeCode),
            Some(agent),
        );
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        let started: Vec<Uuid> = sqlx::query_scalar(
            "SELECT execution_id FROM execution_agent_origins WHERE agent_session_id=?",
        )
        .bind(agent)
        .fetch_all(&container.db.pool)
        .await
        .unwrap();
        assert_eq!(started.len(), 1, "the started execution carries its sender");
        let facts = services::services::autopilot::triage_facts(&container.db.pool, started[0])
            .await
            .unwrap();
        assert_eq!(facts["execution_agent_session"], agent.to_string());
        assert_eq!(
            facts["workspace_agent_sessions"],
            serde_json::json!([agent])
        );
    }

    /// The issue's scenario: while Codex works, the next message is queued for
    /// Claude Code Opus 5.5. The running turn is left alone; when it finishes,
    /// its exit handling starts the message as the official handoff, once.
    #[tokio::test]
    async fn handoff_queued_during_a_turn_waits_for_it_and_starts_once() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let pool = &container.db.pool;
        let queue = container.queued_message_service.clone();
        let (session, codex) = codex_mid_turn(&container, &workspace, &session).await;

        let queued = queue.enqueue(session.id, opus("continue in Claude"));
        let started = container
            .drain_queue_if_idle(&session, &workspace)
            .await
            .unwrap();
        assert!(started.is_none(), "must wait for Codex's turn");
        let running = ExecutionProcess::find_by_id(pool, codex.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.status, ExecutionProcessStatus::Running);
        assert_eq!(coding_requests(&container, session.id).await.len(), 1);

        // Codex's turn ends; its exit handler (holding the drain) runs the queue.
        let exit_handler = queue.hold_drain(session.id);
        ExecutionProcess::update_completion(
            pool,
            codex.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let ctx = ExecutionProcess::load_context(pool, codex.id)
            .await
            .unwrap();
        container
            .finalize_with_queued_followup(&ctx, false, false)
            .await;
        drop(exit_handler);
        let _ = container.drain_queue_if_idle(&session, &workspace).await;

        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 2, "started once: {requests:?}");
        assert_handoff(&requests[1].1, BaseCodingAgent::Codex, "codex-thread");
        // The start failed (no worktree here): back in front, still for Claude.
        let waiting = queue.get_queued(session.id);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].id, queued.id);
        assert!(waiting[0].start_error.is_some());
        assert_eq!(waiting[0].data.executor_config, opus("").executor_config);
    }

    /// Codex ran the session; the next message is queued for Claude Code
    /// Opus 5.5. Its turn is the official handoff in the same session (from
    /// Codex's native session, the user's text kept) and starts once however
    /// many drains look. A start that fails before Claude has a session of its
    /// own waits in front and hands off again on retry, never resuming Codex's
    /// session; once Claude has one, its next message continues it, and a
    /// message queued back for Codex hands off from Claude.
    #[tokio::test]
    async fn queued_message_for_another_agent_hands_off_once() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let pool = &container.db.pool;
        let queue = container.queued_message_service.clone();
        let (session, codex) = codex_mid_turn(&container, &workspace, &session).await;
        ExecutionProcess::update_completion(
            pool,
            codex.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();

        let opus = opus("continue in Claude");
        let queued = queue.enqueue(session.id, opus.clone());
        let _ = tokio::join!(
            container.drain_queue_if_idle(&session, &workspace),
            container.drain_queue_if_idle(&session, &workspace),
        );
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 2, "one start for two drains: {requests:?}");
        assert_handoff(&requests[1].1, BaseCodingAgent::Codex, "codex-thread");
        let ExecutorActionType::CodingAgentInitialRequest(handoff) = &requests[1].1 else {
            unreachable!()
        };
        assert_eq!(handoff.executor_config, opus.executor_config);
        assert_eq!(
            handoff.handoff_user_prompt.as_deref(),
            Some("continue in Claude")
        );
        assert_eq!(
            Session::find_by_id(pool, session.id)
                .await
                .unwrap()
                .unwrap()
                .executor
                .as_deref(),
            Some("CLAUDE_CODE")
        );
        // No worktree here, so the start failed: the message waits in front
        // with the reason, still for Claude.
        let waiting = queue.get_queued(session.id);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].id, queued.id);
        assert!(waiting[0].start_error.is_some());
        assert_eq!(waiting[0].data.executor_config, opus.executor_config);

        // Retry ("send now"): Claude never got a session, so it is the handoff
        // from Codex again, not a resume of Codex's session.
        assert!(queue.promote_to_front(session.id, queued.id));
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 3);
        assert_handoff(&requests[2].1, BaseCodingAgent::Codex, "codex-thread");

        // Claude's turn got its own session.
        CodingAgentTurn::update_agent_session_id(pool, requests[2].0, "claude-session")
            .await
            .unwrap();
        queue.cancel_message(session.id, queued.id).await.unwrap();
        let more = queue.enqueue(session.id, opus.clone());
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 4);
        let ExecutorActionType::CodingAgentFollowUpRequest(follow) = &requests[3].1 else {
            panic!("expected Claude's follow-up, got {:?}", requests[3].1);
        };
        assert_eq!(follow.session_id, "claude-session");

        // A message whose sender didn't pick Codex (an automation's stale
        // config) waits with the mismatch instead of taking the session back.
        queue.cancel_message(session.id, more.id).await.unwrap();
        let stale = queue.enqueue(session.id, follow_up("stale", BaseCodingAgent::Codex));
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        assert_eq!(coding_requests(&container, session.id).await.len(), 4);
        let waiting = queue.get_queued(session.id);
        assert!(
            waiting[0]
                .start_error
                .as_deref()
                .is_some_and(|e| e.contains("Executor mismatch")),
            "{waiting:?}"
        );

        // An agent profile this host doesn't have fails before any turn.
        queue.cancel_message(session.id, stale.id).await.unwrap();
        let mut missing = reserved("missing", BaseCodingAgent::Codex);
        missing.executor_config.variant = Some("NOT_ON_THIS_HOST".into());
        let missing = queue.enqueue(session.id, missing);
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        assert_eq!(coding_requests(&container, session.id).await.len(), 4);
        let waiting = queue.get_queued(session.id);
        assert!(
            waiting[0]
                .start_error
                .as_deref()
                .is_some_and(|e| e.contains("Unknown executor type")),
            "{waiting:?}"
        );

        // Picked back for Codex: the handoff from Claude.
        queue.cancel_message(session.id, missing.id).await.unwrap();
        queue.enqueue(session.id, reserved("back", BaseCodingAgent::Codex));
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        let requests = coding_requests(&container, session.id).await;
        assert_eq!(requests.len(), 5);
        assert_handoff(
            &requests[4].1,
            BaseCodingAgent::ClaudeCode,
            "claude-session",
        );
    }

    /// The steer route's fallback (kill found no child) fails either preparing
    /// the workspace or starting the turn; an idle "send now" on the message
    /// that came back fails again. Each time it stays in front, `b` behind it.
    #[tokio::test]
    async fn steer_fallback_and_send_now_start_failure_keep_the_message() {
        let (container, session, workspace) = queue_test_container().await;
        let queue = &container.queued_message_service;
        let b = queue.enqueue(session.id, follow_up("b", BaseCodingAgent::ClaudeCode));
        let a = queue.enqueue_front(session.id, follow_up("a", BaseCodingAgent::Codex));

        // No repo: the workspace can't be prepared.
        assert!(queue.mark_steering(session.id, a.id));
        container
            .run_steered_message(&session, workspace.clone())
            .await;
        assert!(!queue.is_steering(session.id));
        assert_kept_in_front(&container, &session, a.id, b.id, "no repositories").await;

        // An in-place workspace with a repo prepares fine; the start fails.
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::find_or_create(&container.db.pool, dir.path(), "repo")
            .await
            .unwrap();
        WorkspaceRepo::create_many(
            &container.db.pool,
            workspace.id,
            &[db::models::workspace_repo::CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: "main".into(),
            }],
        )
        .await
        .unwrap();
        sqlx::query("UPDATE workspaces SET in_place = 1, container_ref = ? WHERE id = ?")
            .bind(dir.path().to_string_lossy().to_string())
            .bind(workspace.id)
            .execute(&container.db.pool)
            .await
            .unwrap();
        assert!(queue.mark_steering(session.id, a.id));
        container
            .run_steered_message(&session, workspace.clone())
            .await;
        assert_kept_in_front(&container, &session, a.id, b.id, MISMATCH).await;

        let msg = queue
            .cancel_message(session.id, a.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            container
                .start_queued_followup(&session, &workspace, msg)
                .await
                .is_err()
        );
        assert_kept_in_front(&container, &session, a.id, b.id, MISMATCH).await;
    }

    /// The capture path reads a child's stdout in arbitrary-sized chunks, so a
    /// multi-byte character lands across a boundary as soon as the output is
    /// long enough. The reassembled log must carry the text exactly, with no
    /// U+FFFD — decoding each chunk on its own is what corrupted Korean output
    /// in the persisted logs.
    #[tokio::test]
    async fn decoded_log_stream_survives_chunk_boundaries_in_multibyte_text() {
        use futures::TryStreamExt;

        // Long enough that tokio's reads split it in several places.
        let text = "검증했습니다 ".repeat(4000) + "🎉 끝";
        let reader = std::io::Cursor::new(text.clone().into_bytes());
        let msgs: Vec<LogMsg> = decoded_log_stream(reader, LogMsg::Stdout)
            .try_collect()
            .await
            .unwrap();

        assert!(
            msgs.len() > 1,
            "expected a chunked read, got {}",
            msgs.len()
        );
        let joined: String = msgs
            .iter()
            .map(|m| match m {
                LogMsg::Stdout(s) => s.as_str(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert!(!joined.contains('\u{FFFD}'), "decoded output was corrupted");
        assert_eq!(joined, text);
        assert!(
            msgs.iter()
                .all(|m| !matches!(m, LogMsg::Stdout(s) if s.is_empty())),
            "empty chunks must be dropped"
        );
    }

    /// Give the test workspace a repo, so turn rows can be created. Its path
    /// doesn't exist: a started turn still fails before any agent runs.
    async fn add_test_repo(container: &LocalContainerService, workspace: &Workspace) {
        let pool = &container.db.pool;
        let repo = Repo::find_or_create(pool, Path::new("/nonexistent/queue-repo"), "repo")
            .await
            .unwrap();
        WorkspaceRepo::create_many(
            pool,
            workspace.id,
            &[db::models::workspace_repo::CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: "main".into(),
            }],
        )
        .await
        .unwrap();
    }

    async fn turn_prompts(container: &LocalContainerService, session_id: Uuid) -> Vec<String> {
        ExecutionProcess::find_by_session_id(&container.db.pool, session_id, false)
            .await
            .unwrap()
            .iter()
            .filter_map(|process| match process.executor_action().ok()?.typ() {
                ExecutorActionType::CodingAgentInitialRequest(request) => {
                    Some(request.prompt.clone())
                }
                ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                    Some(request.prompt.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Run a coding turn up to the end of its finalize, as its exit handler
    /// does; the returned hold is that handler still winding down.
    async fn finish_turn(
        container: &LocalContainerService,
        session: &Session,
        workspace: &Workspace,
        prompt: &str,
    ) -> DrainHold {
        let pool = &container.db.pool;
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: prompt.into(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                working_dir: None,
                handoff_from: None,
                handoff_session_id: None,
                handoff_user_prompt: None,
            }),
            None,
        );
        let turn = container
            .create_execution_record(
                workspace,
                session,
                &action,
                &ExecutionProcessRunReason::CodingAgent,
            )
            .await
            .unwrap();
        let exit_handler = container.queued_message_service.hold_drain(session.id);
        ExecutionProcess::update_completion(
            pool,
            turn.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        let ctx = ExecutionProcess::load_context(pool, turn.id).await.unwrap();
        container
            .finalize_with_queued_followup(&ctx, false, false)
            .await;
        exit_handler
    }

    /// The queued messages, front first, and whether the front one failed to
    /// start.
    fn queue_state(container: &LocalContainerService, session_id: Uuid) -> (Vec<String>, bool) {
        let queued = container.queued_message_service.get_queued(session_id);
        let front_failed = queued.first().is_some_and(|m| m.start_error.is_some());
        (
            queued.into_iter().map(|m| m.data.message).collect(),
            front_failed,
        )
    }

    /// The issue's order: turn A finishes, its finalize finds the queue empty,
    /// and only then does a queue request sent during A arrive. Landing after
    /// A's exit handling, the enqueue starts it; landing while that handling
    /// still winds down, the handler's recheck starts the front message. Each
    /// runs once, front first. Every start fails here (no worktree), so the
    /// started message comes back to the front and holds the rest behind it.
    #[tokio::test]
    async fn restored_artifact_queue_never_repeats_a_completed_or_failed_execution() {
        use db::models::session_queued_messages::SessionQueuedMessages;
        use services::services::artifact_interactions::{
            self as inputs, ArtifactInteractionRef, Receipt,
        };

        for scenario in [
            "completed",
            "failed",
            "archived",
            "reopened",
            "broken_receipt",
        ] {
            let failed_start = scenario == "failed";
            let retired = matches!(scenario, "archived" | "reopened");
            let (mut container, session, workspace) = queue_test_container().await;
            add_test_repo(&container, &workspace).await;
            let _logs = SessionLogDir(session.id);
            let reference = ArtifactInteractionRef {
                session_id: session.id,
                execution_id: Uuid::new_v4(),
                request_id: Uuid::new_v4(),
            };
            let receipt: Receipt = serde_json::from_value(serde_json::json!({
                "boot_id": *inputs::BOOT_ID, "dispatch_claimed": false,
                "response": {"action":"submit", "data":{"choice":"run"}},
                "interaction": {
                    "reference": reference, "workspace_id": workspace.id,
                    "owner_host":"local", "owner_id":"owner", "artifact_id":"form",
                    "artifact_hash":"html", "version":"bundle",
                    "schema":{"type":"object", "properties":{"choice":{"type":"string"}}},
                    "delivery":"follow_up", "state":"accepted",
                    "created_at": Utc::now(), "expires_at": Utc::now() + chrono::Duration::hours(1),
                    "result_process_id":null, "error":null,
                }
            }))
            .unwrap();
            {
                let _guard = inputs::LOCK.lock().await;
                inputs::save(&receipt).await.unwrap();
            }
            let data = follow_up("artifact response", BaseCodingAgent::ClaudeCode);
            let message = container.queued_message_service.enqueue_artifact(
                session.id,
                data.clone(),
                reference.clone(),
            );
            if scenario == "broken_receipt" {
                let mut other = receipt.clone();
                other.interaction.reference.request_id = Uuid::new_v4();
                inputs::save(&other).await.unwrap();
                container.queued_message_service.enqueue_artifact(
                    session.id,
                    data.clone(),
                    other.interaction.reference.clone(),
                );
                container.queued_message_service.enqueue(
                    session.id,
                    follow_up("ordinary message", BaseCodingAgent::ClaudeCode),
                );
                tokio::fs::remove_file(
                    services::services::artifacts::directory(session.id, reference.execution_id)
                        .join("interactions")
                        .join(format!("{}.json", reference.request_id)),
                )
                .await
                .unwrap();
                assert!(container.archive_workspace(workspace.id).await.is_err());
                assert!(
                    Workspace::find_by_id(&container.db.pool, workspace.id)
                        .await
                        .unwrap()
                        .unwrap()
                        .archived
                );
                assert_eq!(
                    inputs::load(&other.interaction.reference)
                        .await
                        .unwrap()
                        .interaction
                        .state,
                    inputs::ArtifactInteractionState::Cancelled
                );
                let remaining = container.queued_message_service.get_queued(session.id);
                assert_eq!(remaining.len(), 2);
                assert!(
                    remaining
                        .iter()
                        .any(|q| q.data.message == "ordinary message")
                );
                assert!(
                    remaining
                        .iter()
                        .any(|q| q.id == message.id && q.start_error.is_some())
                );
                continue;
            }
            if retired {
                container.archive_workspace(workspace.id).await.unwrap();
                assert!(!container.queued_message_service.has_queued(session.id));
                if scenario == "reopened" {
                    Workspace::set_archived(&container.db.pool, workspace.id, false)
                        .await
                        .unwrap();
                }
            } else if failed_start {
                // The execution row exists, but the absent worktree prevents spawning.
                assert!(
                    container
                        .drain_queue_if_idle(&session, &workspace)
                        .await
                        .is_err()
                );
                assert!(!container.queued_message_service.has_queued(session.id));
                assert_eq!(
                    inputs::load(&reference).await.unwrap().interaction.state,
                    inputs::ArtifactInteractionState::Failed
                );
            } else {
                let (record, _) = container
                    .create_followup_record(&session, &workspace, &data, Some(&reference))
                    .await
                    .unwrap();
                ExecutionProcess::update_completion(
                    &container.db.pool,
                    record.id,
                    ExecutionProcessStatus::Completed,
                    Some(0),
                )
                .await
                .unwrap();
            }
            let first = inputs::load(&reference)
                .await
                .unwrap()
                .interaction
                .result_process_id;
            assert_eq!(first.is_some(), !retired);
            // Reproduce a failed durable queue deletion followed by a server restart.
            SessionQueuedMessages::upsert(
                &container.db.pool,
                session.id,
                &serde_json::to_string(&vec![message.clone()]).unwrap(),
            )
            .await
            .unwrap();
            container.queued_message_service =
                QueuedMessageService::load(container.db.pool.clone()).await;
            assert!(
                container
                    .queued_message_service
                    .promote_to_front(session.id, message.id)
            );
            assert!(
                container
                    .drain_queue_if_idle(&session, &workspace)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(!container.queued_message_service.has_queued(session.id));
            let prompts = turn_prompts(&container, session.id).await;
            if retired {
                assert!(prompts.is_empty());
            } else {
                assert_eq!(prompts, ["artifact response"]);
            }
            assert_eq!(
                inputs::load(&reference)
                    .await
                    .unwrap()
                    .interaction
                    .result_process_id,
                first
            );
        }
    }

    #[tokio::test]
    async fn queued_message_after_last_finalize_runs_once_in_order() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let queue = container.queued_message_service.clone();

        // After A's exit handling ended: the enqueue itself starts it.
        drop(finish_turn(&container, &session, &workspace, "a").await);
        assert!(queue.get_queued(session.id).is_empty());
        let m1 = queue.enqueue(session.id, follow_up("m1", BaseCodingAgent::ClaudeCode));
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        assert_eq!(turn_prompts(&container, session.id).await, ["a", "m1"]);
        assert_eq!(
            queue_state(&container, session.id),
            (vec!["m1".to_string()], true)
        );
        queue.cancel_message(session.id, m1.id).await.unwrap();

        // While B's exit handling still winds down: left to its recheck.
        let b_exit_handler = finish_turn(&container, &session, &workspace, "b").await;
        for text in ["m2", "m3"] {
            queue.enqueue(session.id, follow_up(text, BaseCodingAgent::ClaudeCode));
            let started = container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap();
            assert!(started.is_none(), "{text} must wait for B's exit handler");
        }
        assert_eq!(turn_prompts(&container, session.id).await, ["a", "m1", "b"]);
        drop(b_exit_handler);
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        // Only the front message started; m3 waits behind its failure.
        assert_eq!(
            turn_prompts(&container, session.id).await,
            ["a", "m1", "b", "m2"]
        );
        assert_eq!(
            queue_state(&container, session.id),
            (vec!["m2".to_string(), "m3".to_string()], true)
        );
    }

    /// The composer draft is the user's next message, not a queued one:
    /// starting a queued message (idle drain, a finished turn's next message,
    /// a steer) leaves it alone.
    #[tokio::test]
    async fn starting_a_queued_message_keeps_the_composer_draft() {
        use db::models::scratch::{Scratch, ScratchPayload, ScratchType, UpdateScratch};

        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let pool = &container.db.pool;
        let queue = &container.queued_message_service;
        let draft = UpdateScratch {
            payload: ScratchPayload::DraftFollowUp(follow_up("next", BaseCodingAgent::ClaudeCode)),
        };
        Scratch::update(pool, session.id, &ScratchType::DraftFollowUp, &draft)
            .await
            .unwrap();
        let draft_kept = || async {
            let kept = Scratch::find_by_id(pool, session.id, &ScratchType::DraftFollowUp)
                .await
                .unwrap();
            matches!(
                kept.map(|s| s.payload),
                Some(ScratchPayload::DraftFollowUp(d)) if d.message == "next"
            )
        };

        drop(finish_turn(&container, &session, &workspace, "a").await);
        queue.enqueue(session.id, follow_up("m1", BaseCodingAgent::ClaudeCode));
        let _ = container.drain_queue_if_idle(&session, &workspace).await;
        assert_eq!(turn_prompts(&container, session.id).await, ["a", "m1"]);
        assert!(draft_kept().await, "idle drain");
        queue.clear_queue(session.id).await.unwrap();

        let turn = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed);
        queue.enqueue(session.id, follow_up("m2", BaseCodingAgent::ClaudeCode));
        container
            .finalize_with_queued_followup(&turn, false, false)
            .await;
        assert!(draft_kept().await, "finished turn");
        queue.clear_queue(session.id).await.unwrap();

        let killed = finished_turn(&session, &workspace, ExecutionProcessStatus::Killed);
        let m3 = queue.enqueue(session.id, follow_up("m3", BaseCodingAgent::ClaudeCode));
        assert!(queue.mark_steering(session.id, m3.id));
        container
            .handle_execution_post_completion(&killed, None)
            .await
            .unwrap();
        assert!(draft_kept().await, "steer");
    }

    /// A failed or stopped turn drops what was queued behind it, not a message
    /// sent once it had ended (the follow-up route queues a send while the turn
    /// finishes): that one is left for the exit handler's drain to start.
    #[tokio::test]
    async fn ended_turn_keeps_a_message_sent_while_it_finishes() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let queue = container.queued_message_service.clone();

        for status in [
            ExecutionProcessStatus::Failed,
            ExecutionProcessStatus::Killed,
        ] {
            queue.enqueue(session.id, follow_up("behind", BaseCodingAgent::ClaudeCode));
            std::thread::sleep(Duration::from_millis(5));
            let turn = finished_turn(&session, &workspace, status.clone());
            std::thread::sleep(Duration::from_millis(5));
            let exit_handler = queue.hold_drain(session.id);
            queue.enqueue(session.id, follow_up("after", BaseCodingAgent::ClaudeCode));

            container
                .finalize_with_queued_followup(&turn, false, false)
                .await;
            assert_eq!(
                queue_state(&container, session.id),
                (vec!["after".to_string()], false),
                "{status:?}"
            );
            drop(exit_handler);
            let _ = container.drain_queue_if_idle(&session, &workspace).await;
            assert_eq!(
                turn_prompts(&container, session.id)
                    .await
                    .last()
                    .map(String::as_str),
                Some("after"),
                "{status:?}"
            );
            queue.clear_queue(session.id).await.unwrap();
        }
    }

    /// A turn that fails to spawn: a queued message's start (here a finalize
    /// drain) keeps the rest of the queue behind it, while any other start
    /// with nobody left to drain the queue drops it, as its finalize would.
    #[tokio::test]
    async fn spawn_failure_keeps_the_queue_only_behind_a_queued_message() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let queue = &container.queued_message_service;

        for text in ["q1", "q2"] {
            queue.enqueue(session.id, follow_up(text, BaseCodingAgent::ClaudeCode));
        }
        drop(finish_turn(&container, &session, &workspace, "a").await);
        assert_eq!(turn_prompts(&container, session.id).await, ["a", "q1"]);
        assert_eq!(
            queue_state(&container, session.id),
            (vec!["q1".to_string(), "q2".to_string()], true)
        );

        queue.clear_queue(session.id).await.unwrap();
        queue.enqueue(session.id, follow_up("q3", BaseCodingAgent::ClaudeCode));
        let direct = follow_up("direct", BaseCodingAgent::ClaudeCode);
        assert!(
            container
                .start_followup_for_session(&session, &workspace, &direct, None)
                .await
                .is_err()
        );
        assert_eq!(
            turn_prompts(&container, session.id).await,
            ["a", "q1", "direct"]
        );
        assert!(!queue.has_queued(session.id));
    }

    /// The real exit handler: a message queued while a process runs is left
    /// to it, and once the process ends its recheck starts the message, once.
    /// A parallel setup script has no finalize, so only the recheck can.
    #[tokio::test]
    async fn exit_handler_starts_message_queued_while_it_ran() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        let (container, session, mut workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        // The script runs in the temp dir until `go` exists; its context only
        // spares it the background priority setup scripts get, which can stall
        // it for seconds on a busy machine. The stored row keeps no worktree,
        // so the follow-up started later fails before any agent spawns.
        workspace.container_ref = Some(dir.path().to_string_lossy().into_owned());
        let setup = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: format!("while [ ! -f '{}' ]; do sleep 0.05; done", go.display()),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::ToolInstallScript,
                working_dir: None,
            }),
            None,
        );
        let record = container
            .create_execution_record(
                &workspace,
                &session,
                &setup,
                &ExecutionProcessRunReason::SetupScript,
            )
            .await
            .unwrap();
        container
            .finish_execution_spawn(&workspace, &session, &record, &setup)
            .await
            .unwrap();

        container
            .queued_message_service
            .enqueue(session.id, follow_up("m1", BaseCodingAgent::ClaudeCode));
        let started = container
            .drain_queue_if_idle(&session, &workspace)
            .await
            .unwrap();
        assert!(
            started.is_none(),
            "the running script's exit handler owns it"
        );

        std::fs::write(&go, "").unwrap();
        let exit_handler = container
            .take_exit_monitor_handle(&record.id)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(60), exit_handler)
            .await
            .expect("the script's exit handler never finished")
            .unwrap();
        assert_eq!(turn_prompts(&container, session.id).await, ["m1"]);
        assert_eq!(
            queue_state(&container, session.id),
            (vec!["m1".to_string()], true)
        );
    }

    /// Stuck output tasks cost the exit handler their cap, not the session: a
    /// storage task blocked in synchronous work (a watcher stop spinning in a
    /// drop), a normalizer that never ends and a pipeline never marked ready.
    /// A send while it finishes is the route's queue case (no turn running,
    /// drain held), and the handler still starts that message once done.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exit_handler_finishes_past_stuck_output_tasks() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        let (container, session, mut workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        workspace.container_ref = Some(dir.path().to_string_lossy().into_owned());
        let setup = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: format!("while [ ! -f '{}' ]; do sleep 0.05; done", go.display()),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::ToolInstallScript,
                working_dir: None,
            }),
            None,
        );
        let record = container
            .create_execution_record(
                &workspace,
                &session,
                &setup,
                &ExecutionProcessRunReason::SetupScript,
            )
            .await
            .unwrap();
        container
            .finish_execution_spawn(&workspace, &session, &record, &setup)
            .await
            .unwrap();

        let release = Arc::new(AtomicBool::new(false));
        let storage = tokio::spawn({
            let release = release.clone();
            async move {
                while !release.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });
        container.add_db_stream_handle(record.id, storage).await;
        let normalizer = tokio::spawn(std::future::pending::<()>());
        let normalizer_task = normalizer.abort_handle();
        container
            .store_normalizer_handles(record.id, vec![normalizer])
            .await;
        container.output_pipeline.remove(record.id).await;

        std::fs::write(&go, "").unwrap();
        let pool = &container.db.pool;
        tokio::time::timeout(Duration::from_secs(60), async {
            while ExecutionProcess::has_running_non_dev_server_processes_for_session(
                pool, session.id,
            )
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the script never completed");
        assert!(container.queued_message_service.is_drain_held(session.id));
        container
            .queued_message_service
            .enqueue(session.id, follow_up("m1", BaseCodingAgent::ClaudeCode));
        assert!(
            container
                .drain_queue_if_idle(&session, &workspace)
                .await
                .unwrap()
                .is_none(),
            "the finishing turn's exit handler owns the queue"
        );

        let exit_handler = container
            .take_exit_monitor_handle(&record.id)
            .await
            .unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(30), exit_handler).await;
        release.store(true, Ordering::Relaxed);
        finished
            .expect("the exit handler waited on stuck output tasks")
            .unwrap();
        assert!(normalizer_task.is_finished(), "the normalizer was aborted");
        tokio::time::timeout(
            Duration::from_millis(10),
            container.session_finalization.wait_until_ready(session.id),
        )
        .await
        .expect("the follow-up barrier stayed closed");
        assert_eq!(turn_prompts(&container, session.id).await, ["m1"]);
        assert_eq!(
            queue_state(&container, session.id),
            (vec!["m1".to_string()], true)
        );
    }

    #[tokio::test]
    async fn stopping_scripts_discards_their_queue_without_affecting_sibling_sessions() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        for reason in [
            ExecutionProcessRunReason::SetupScript,
            ExecutionProcessRunReason::CleanupScript,
        ] {
            let (container, session, mut workspace) = queue_test_container().await;
            add_test_repo(&container, &workspace).await;
            let _logs = SessionLogDir(session.id);
            let dir = tempfile::tempdir().unwrap();
            workspace.container_ref = Some(dir.path().to_string_lossy().into_owned());
            let script = ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: "sleep 60".into(),
                    language: ScriptRequestLanguage::Bash,
                    // Avoid background QoS starving the test on a loaded host.
                    context: ScriptContext::ToolInstallScript,
                    working_dir: None,
                }),
                None,
            );
            let record = container
                .create_execution_record(&workspace, &session, &script, &reason)
                .await
                .unwrap();
            container
                .finish_execution_spawn(&workspace, &session, &record, &script)
                .await
                .unwrap();
            let sibling = Session::create(
                &container.db.pool,
                &CreateSession {
                    executor: None,
                    variant: None,
                    name: None,
                },
                Uuid::new_v4(),
                workspace.id,
            )
            .await
            .unwrap();
            for id in [session.id, sibling.id] {
                container
                    .queued_message_service
                    .enqueue(id, follow_up("queued", BaseCodingAgent::Codex));
            }

            container
                .try_stop(&workspace, false, Some(session.id))
                .await
                .unwrap();
            let monitor = container
                .take_exit_monitor_handle(&record.id)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(15), monitor)
                .await
                .expect("stopped script did not finalize")
                .unwrap();

            let rows = ExecutionProcess::find_by_session_id(&container.db.pool, session.id, false)
                .await
                .unwrap();
            assert_eq!(
                rows.len(),
                1,
                "stopping a script must not start a queued turn"
            );
            assert_eq!(rows[0].status, ExecutionProcessStatus::Killed);
            assert!(!container.queued_message_service.has_queued(session.id));
            assert!(container.queued_message_service.has_queued(sibling.id));
            assert!(!container.has_live_child(record.id).await);
        }
    }

    /// A server shutdown kills running turns, but that isn't the user's stop:
    /// the queue behind each stays in `session_queued_messages`, no start
    /// touches it, and the next start restores it in order with its executor
    /// settings, front held. Covers every kill: a cleanup whose exit handler
    /// finalizes it, a parallel setup whose exit handler drains the queue
    /// instead, a coding turn whose child never registered and one whose
    /// start is still pending.
    #[tokio::test]
    async fn shutdown_kill_keeps_the_queue_for_the_next_start() {
        use db::models::pending_execution_start::PendingExecutionStart;
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        let (mut container, base, mut workspace) = queue_test_container().await;
        let pool = container.db.pool.clone();
        container.queued_message_service = QueuedMessageService::load(pool.clone()).await;
        add_test_repo(&container, &workspace).await;
        let dir = tempfile::tempdir().unwrap();
        workspace.container_ref = Some(dir.path().to_string_lossy().into_owned());
        let script = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "sleep 60".into(),
                language: ScriptRequestLanguage::Bash,
                // Avoid background QoS starving the test on a loaded host.
                context: ScriptContext::ToolInstallScript,
                working_dir: None,
            }),
            None,
        );
        let coding = finished_turn(&base, &workspace, ExecutionProcessStatus::Completed)
            .execution_process
            .executor_action()
            .unwrap()
            .clone();
        // Codex fails to start in these Claude Code sessions, so a start
        // attempt would leave its error on the front message.
        let mut tuned = follow_up("second", BaseCodingAgent::Codex);
        tuned.executor_config.model_id = Some("gpt-test".into());
        tuned.executor_config.reasoning_id = Some("high".into());

        let mut turns = Vec::new();
        let mut monitors = Vec::new();
        let mut _logs = Vec::new();
        for (reason, start) in [
            (ExecutionProcessRunReason::CleanupScript, "spawned"),
            (ExecutionProcessRunReason::SetupScript, "spawned"),
            (ExecutionProcessRunReason::CodingAgent, "unstarted"),
            (ExecutionProcessRunReason::CodingAgent, "pending"),
        ] {
            let session = Session::create(
                &pool,
                &CreateSession {
                    executor: Some(BaseCodingAgent::ClaudeCode.to_string()),
                    variant: None,
                    name: None,
                },
                Uuid::new_v4(),
                workspace.id,
            )
            .await
            .unwrap();
            _logs.push(SessionLogDir(session.id));
            let action = if start == "spawned" { &script } else { &coding };
            let record = container
                .create_execution_record(&workspace, &session, action, &reason)
                .await
                .unwrap();
            match start {
                "spawned" => {
                    container
                        .finish_execution_spawn(&workspace, &session, &record, action)
                        .await
                        .unwrap();
                    monitors.push(record.id);
                }
                "pending" => {
                    PendingExecutionStart::create(
                        &pool,
                        record.id,
                        workspace.id,
                        session.id,
                        Uuid::new_v4(),
                    )
                    .await
                    .unwrap();
                }
                _ => {}
            }
            let mut sent = Vec::new();
            for data in [follow_up("first", BaseCodingAgent::Codex), tuned.clone()] {
                sent.push(
                    container
                        .queued_message_service
                        .enqueue_durable(session.id, data)
                        .await
                        .unwrap(),
                );
            }
            turns.push((session.id, sent));
        }

        container.kill_all_running_processes().await.unwrap();
        for id in monitors {
            let monitor = container.take_exit_monitor_handle(&id).await.unwrap();
            tokio::time::timeout(Duration::from_secs(60), monitor)
                .await
                .expect("killed script did not finalize")
                .unwrap();
        }

        let mut after = Vec::new();
        for (session, _) in &turns {
            let statuses: Vec<_> = ExecutionProcess::find_by_session_id(&pool, *session, false)
                .await
                .unwrap()
                .into_iter()
                .map(|process| process.status)
                .collect();
            after.push((statuses, queue_state(&container, *session)));
            // Anything still pending reaches the DB before it's read back.
            container
                .queued_message_service
                .flush(*session)
                .await
                .unwrap();
        }
        let kept = (
            vec![ExecutionProcessStatus::Killed],
            (vec!["first".to_string(), "second".to_string()], false),
        );
        assert_eq!(after, vec![kept; 4]);

        let restored = QueuedMessageService::load(pool).await;
        for (session, sent) in turns {
            let back = restored.get_queued(session);
            assert_eq!(
                back.iter()
                    .map(|m| (m.id, &m.data.executor_config))
                    .collect::<Vec<_>>(),
                sent.iter()
                    .map(|m| (m.id, &m.data.executor_config))
                    .collect::<Vec<_>>(),
            );
            assert!(back[0].start_error.is_some(), "a restored queue waits");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_stop_returns_before_slow_output_drain_without_losing_logs() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        let (container, session, mut workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let dir = tempfile::tempdir().unwrap();
        workspace.container_ref = Some(dir.path().to_string_lossy().into_owned());
        let script = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "sleep 60".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::ToolInstallScript,
                working_dir: None,
            }),
            None,
        );
        let record = container
            .create_execution_record(
                &workspace,
                &session,
                &script,
                &ExecutionProcessRunReason::SetupScript,
            )
            .await
            .unwrap();
        container
            .finish_execution_spawn(&workspace, &session, &record, &script)
            .await
            .unwrap();
        let store = container.get_msg_store_by_id(&record.id).await.unwrap();
        let pgid = container
            .get_child_from_store(&record.id)
            .await
            .unwrap()
            .read()
            .await
            .id()
            .unwrap();
        let cancel = CancellationToken::new();
        container
            .add_cancellation_token(record.id, cancel.clone())
            .await;
        let cooperative_exit = tokio::spawn(async move {
            cancel.cancelled().await;
            nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGTERM,
            )
            .unwrap();
        });
        let forwarder = container.take_forwarder_handle(&record.id).await.unwrap();
        let (release, drain) = tokio::sync::oneshot::channel();
        let late_store = store.clone();
        container
            .add_forwarder_handle(
                record.id,
                tokio::spawn(async move {
                    forwarder.await.unwrap();
                    drain.await.unwrap();
                    late_store.push(LogMsg::Stdout("late output".into()));
                }),
            )
            .await;

        // A slow forwarder still owns the final logs when stop returns.
        let stopped = tokio::time::timeout(
            Duration::from_secs(3),
            container.stop_execution(&record, ExecutionProcessStatus::Killed),
        )
        .await;
        let still_draining = container.get_msg_store_by_id(&record.id).await.is_some();
        release.send(()).unwrap();
        cooperative_exit.await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            container.session_finalization.wait_until_ready(session.id),
        )
        .await
        .unwrap();

        stopped
            .expect("stop waited for the slow output drain")
            .unwrap();
        assert!(
            still_draining,
            "stop removed the output store before the finalizer drained it"
        );
        let history = store.get_history();
        let late = history
            .iter()
            .position(|msg| matches!(msg, LogMsg::Stdout(text) if text == "late output"))
            .unwrap();
        let finished = history
            .iter()
            .position(|msg| matches!(msg, LogMsg::StorageFinished))
            .unwrap();
        assert!(
            late < finished,
            "late output arrived after storage shut down"
        );
        assert!(!container.has_live_child(record.id).await);
    }

    #[tokio::test]
    async fn followups_wait_for_scripts_without_bypassing_sequential_setup() {
        use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};

        for reason in [
            ExecutionProcessRunReason::SetupScript,
            ExecutionProcessRunReason::CleanupScript,
            ExecutionProcessRunReason::ArchiveScript,
        ] {
            let (container, session, workspace) = queue_test_container().await;
            add_test_repo(&container, &workspace).await;
            let _logs = SessionLogDir(session.id);
            let dir = tempfile::tempdir().unwrap();
            let mut script_workspace = workspace.clone();
            script_workspace.container_ref = Some(dir.path().to_string_lossy().into_owned());
            let next = (reason == ExecutionProcessRunReason::SetupScript).then(|| {
                Box::new(
                    finished_turn(&session, &workspace, ExecutionProcessStatus::Completed)
                        .execution_process
                        .executor_action()
                        .unwrap()
                        .clone(),
                )
            });
            let script = ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: "sleep 60".into(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::ToolInstallScript,
                    working_dir: None,
                }),
                next,
            );
            let record = container
                .create_execution_record(&script_workspace, &session, &script, &reason)
                .await
                .unwrap();
            container
                .finish_execution_spawn(&script_workspace, &session, &record, &script)
                .await
                .unwrap();
            let message = container
                .queued_message_service
                .enqueue(session.id, follow_up("next", BaseCodingAgent::ClaudeCode));
            let dequeued = container
                .queued_message_service
                .take_next(session.id)
                .unwrap();
            let result = container
                .start_queued_followup(&session, &workspace, dequeued)
                .await;
            let early_turns = turn_prompts(&container, session.id).await;
            let queued = container.queued_message_service.get_queued(session.id);
            container
                .try_stop(&script_workspace, false, Some(session.id))
                .await
                .unwrap();
            let monitor = container
                .take_exit_monitor_handle(&record.id)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(15), monitor)
                .await
                .unwrap()
                .unwrap();
            assert!(result.unwrap().is_none());
            assert!(
                early_turns.is_empty(),
                "{reason:?} must finish before a new turn"
            );
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].id, message.id);
            assert_eq!(queued[0].data.message, "next");
            assert!(
                turn_prompts(&container, session.id).await.is_empty(),
                "stop must also cancel the chain"
            );
        }
    }

    #[tokio::test]
    async fn dev_server_does_not_block_followups() {
        let (container, session, workspace) = queue_test_container().await;
        add_test_repo(&container, &workspace).await;
        let _logs = SessionLogDir(session.id);
        let action = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed)
            .execution_process
            .executor_action()
            .unwrap()
            .clone();
        container
            .create_execution_record(
                &workspace,
                &session,
                &action,
                &ExecutionProcessRunReason::DevServer,
            )
            .await
            .unwrap();
        // The deliberately missing worktree prevents launching an actual agent.
        assert!(
            container
                .start_followup_for_session(
                    &session,
                    &workspace,
                    &follow_up("next", BaseCodingAgent::ClaudeCode),
                    None
                )
                .await
                .is_err()
        );
        assert!(
            turn_prompts(&container, session.id)
                .await
                .contains(&"next".to_string())
        );
        assert!(!container.queued_message_service.has_queued(session.id));
    }

    #[tokio::test]
    async fn pending_cancel_and_resume_claim_have_only_one_winner() {
        use db::models::pending_execution_start::PendingExecutionStart;

        for watcher_first in [false, true] {
            let (container, session, workspace) = queue_test_container().await;
            add_test_repo(&container, &workspace).await;
            let action = finished_turn(&session, &workspace, ExecutionProcessStatus::Completed)
                .execution_process
                .executor_action()
                .unwrap()
                .clone();
            let record = container
                .create_execution_record(
                    &workspace,
                    &session,
                    &action,
                    &ExecutionProcessRunReason::CodingAgent,
                )
                .await
                .unwrap();
            let pool = &container.db.pool;
            PendingExecutionStart::create(
                pool,
                record.id,
                workspace.id,
                session.id,
                Uuid::new_v4(),
            )
            .await
            .unwrap();
            container
                .queued_message_service
                .enqueue(session.id, follow_up("queued", BaseCodingAgent::ClaudeCode));
            if watcher_first {
                assert_eq!(
                    PendingExecutionStart::delete_by_process_id(pool, record.id)
                        .await
                        .unwrap(),
                    1
                );
            }
            let cancelled = container
                .complete_pending_execution(record.id, session.id, ExecutionProcessStatus::Killed)
                .await
                .unwrap();
            assert_eq!(cancelled, !watcher_first);
            assert_eq!(
                PendingExecutionStart::delete_by_process_id(pool, record.id)
                    .await
                    .unwrap(),
                0
            );
            let actual = ExecutionProcess::find_by_id(pool, record.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                actual.status,
                if watcher_first {
                    ExecutionProcessStatus::Running
                } else {
                    ExecutionProcessStatus::Killed
                }
            );
            assert_eq!(
                container.queued_message_service.has_queued(session.id),
                watcher_first
            );
            assert_eq!(
                container.msg_stores.read().await.contains_key(&record.id),
                watcher_first
            );

            // A delayed second cancellation must leave a replacement and its queue alone.
            let replacement = container
                .create_execution_record(
                    &workspace,
                    &session,
                    &action,
                    &ExecutionProcessRunReason::CodingAgent,
                )
                .await
                .unwrap();
            PendingExecutionStart::create(
                pool,
                replacement.id,
                workspace.id,
                session.id,
                Uuid::new_v4(),
            )
            .await
            .unwrap();
            let fresh = container
                .queued_message_service
                .enqueue(session.id, follow_up("fresh", BaseCodingAgent::ClaudeCode));
            assert!(
                !container
                    .complete_pending_execution(
                        record.id,
                        session.id,
                        ExecutionProcessStatus::Killed
                    )
                    .await
                    .unwrap()
            );
            assert_eq!(
                ExecutionProcess::find_by_id(pool, replacement.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                ExecutionProcessStatus::Running
            );
            assert!(
                PendingExecutionStart::find_by_process_id(pool, replacement.id)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                container
                    .queued_message_service
                    .get_queued(session.id)
                    .iter()
                    .any(|m| m.id == fresh.id)
            );
        }
    }

    /// Logs of the failed starts land under the real `dev_assets/sessions/`.
    pub(super) struct SessionLogDir(pub(super) Uuid);

    impl Drop for SessionLogDir {
        fn drop(&mut self) {
            let _ =
                std::fs::remove_dir_all(utils::execution_logs::process_logs_session_dir(self.0));
        }
    }
}

/// A coding turn that made changes chains its cleanup script(s); a message is
/// queued behind it. Whether a cleanup fails before its row or child exists or
/// after it ran — even if a later cleanup in the chain succeeds — the chain
/// must end with nothing running, the message neither run nor lost, and the
/// queue held for the user to resume.
#[cfg(test)]
mod cleanup_failure_queue_tests {
    use db::models::{
        execution_process::CreateExecutionProcess,
        execution_process_repo_state::CreateExecutionProcessRepoState, scratch::DraftFollowUpData,
        workspace::CreateWorkspace, workspace_repo::CreateWorkspaceRepo,
    };
    use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::{tests::SessionLogDir, *};

    struct Chain {
        container: LocalContainerService,
        coding: ExecutionContext,
        _dir: tempfile::TempDir,
        _logs: SessionLogDir,
    }

    /// One repo per `(script, repo_dir)`, their cleanups chained in order.
    /// `repo_dir`: whether that cleanup's working directory exists, i.e.
    /// whether its child can spawn at all.
    async fn finished_coding_turn(cleanups: &[(&str, bool)]) -> Chain {
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(dir.path().join("db.sqlite"))
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let container = super::tests::container_on(pool.clone());

        let mut repos = Vec::new();
        for i in 0..cleanups.len() {
            let name = format!("repo{i}");
            repos.push(
                Repo::find_or_create(&pool, &dir.path().join("source").join(&name), &name)
                    .await
                    .unwrap(),
            );
        }
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/cleanup".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        for (repo, (_, repo_dir)) in repos.iter().zip(cleanups) {
            if *repo_dir {
                std::fs::create_dir_all(worktree.join(&repo.name)).unwrap();
            }
        }
        Workspace::update_container_ref(&pool, workspace.id, &worktree.to_string_lossy())
            .await
            .unwrap();
        WorkspaceRepo::create_many(
            &pool,
            workspace.id,
            &repos
                .iter()
                .map(|repo| CreateWorkspaceRepo {
                    repo_id: repo.id,
                    target_branch: "main".into(),
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: None,
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        let logs = SessionLogDir(session.id);

        let cleanup = repos
            .iter()
            .zip(cleanups)
            .map(|(repo, (script, _))| {
                ExecutorAction::new(
                    ExecutorActionType::ScriptRequest(ScriptRequest {
                        script: script.to_string(),
                        language: ScriptRequestLanguage::Bash,
                        context: ScriptContext::CleanupScript,
                        working_dir: Some(repo.name.clone()),
                    }),
                    None,
                )
            })
            .reduce(ExecutorAction::append_action)
            .unwrap();
        let coding = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: "A".into(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                working_dir: None,
                handoff_from: None,
                handoff_session_id: None,
                handoff_user_prompt: None,
            }),
            Some(Box::new(cleanup)),
        );
        let process = ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id: session.id,
                executor_action: coding,
                run_reason: ExecutionProcessRunReason::CodingAgent,
            },
            Uuid::new_v4(),
            // A start HEAD the worktree no longer has: the turn made changes,
            // so its cleanup is due.
            &repos
                .iter()
                .map(|repo| CreateExecutionProcessRepoState {
                    repo_id: repo.id,
                    before_head_commit: Some("0".repeat(40)),
                    after_head_commit: None,
                    merge_commit: None,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        ExecutionProcess::update_completion(
            &pool,
            process.id,
            ExecutionProcessStatus::Completed,
            Some(0),
        )
        .await
        .unwrap();
        container.queued_message_service.enqueue(
            session.id,
            DraftFollowUpData {
                message: "B".into(),
                // Not A's executor: should B ever start by mistake, it fails the
                // executor check instead of launching a real agent.
                executor_config: ExecutorConfig::new(BaseCodingAgent::Codex),
                handoff: false,
                autopilot_policy: false,
            },
        );

        Chain {
            coding: ExecutionProcess::load_context(&pool, process.id)
                .await
                .unwrap(),
            container,
            _dir: dir,
            _logs: logs,
        }
    }

    impl Chain {
        /// A's completion as its exit monitor runs it: under A's drain hold,
        /// then the recheck once that is released.
        async fn finish_coding_turn(&self) {
            let ctx = &self.coding;
            let exit_handler = self
                .container
                .queued_message_service
                .hold_drain(ctx.session.id);
            self.container
                .handle_execution_post_completion(ctx, Some(0))
                .await
                .unwrap();
            drop(exit_handler);
            self.container
                .drain_queue_if_idle(&ctx.session, &ctx.workspace)
                .await
                .unwrap();
        }

        /// The cleanup rows in start order, asserting B never ran: the only
        /// coding turn is A.
        async fn cleanup_rows(&self) -> Vec<ExecutionProcess> {
            let rows = ExecutionProcess::find_by_session_id(
                &self.container.db.pool,
                self.coding.session.id,
                false,
            )
            .await
            .unwrap();
            let (cleanups, others): (Vec<_>, Vec<_>) = rows
                .into_iter()
                .partition(|p| p.run_reason == ExecutionProcessRunReason::CleanupScript);
            assert_eq!(
                others.iter().map(|p| p.id).collect::<Vec<_>>(),
                [self.coding.execution_process.id],
                "{others:?}"
            );
            cleanups
        }

        async fn wait_for_exit(&self, process: &ExecutionProcess) {
            let monitor = self
                .container
                .take_exit_monitor_handle(&process.id)
                .await
                .expect("a spawned cleanup finishes the chain from its exit monitor");
            // Generous: cleanup scripts run at background QoS (`nice` +
            // `taskpolicy -b`), which a loaded machine can starve for a while.
            tokio::time::timeout(Duration::from_secs(120), monitor)
                .await
                .unwrap()
                .unwrap();
        }

        /// Nothing runs and B waits in front, held with `reason`.
        async fn assert_ended_with_b_held(&self, reason: &str) {
            assert!(
                !ExecutionProcess::has_running_non_dev_server_processes_for_session(
                    &self.container.db.pool,
                    self.coding.session.id,
                )
                .await
                .unwrap()
            );
            let queued = self
                .container
                .queued_message_service
                .get_queued(self.coding.session.id);
            let [b] = &queued[..] else {
                panic!("queued message was lost: {queued:?}");
            };
            assert_eq!(b.data.message, "B");
            assert!(
                b.start_error.as_deref().is_some_and(|e| e.contains(reason)),
                "queue must wait for the user, not a turn: {:?}",
                b.start_error
            );
        }
    }

    #[tokio::test]
    async fn cleanup_that_cannot_spawn_ends_the_chain_and_holds_the_queue() {
        let chain = finished_coding_turn(&[("true", false)]).await;

        chain.finish_coding_turn().await;

        let [cleanup] = &chain.cleanup_rows().await[..] else {
            panic!("expected one cleanup row");
        };
        assert_eq!(cleanup.status, ExecutionProcessStatus::Failed);
        assert!(
            chain
                .container
                .take_exit_monitor_handle(&cleanup.id)
                .await
                .is_none(),
            "no child, so no exit event will ever finish this chain"
        );
        let log = std::fs::read_to_string(utils::execution_logs::process_log_file_path(
            chain.coding.session.id,
            cleanup.id,
        ))
        .unwrap();
        assert!(log.contains("Failed to start execution"), "{log}");
        // vibe's cleanup-fix prompt gets that error, not an empty log.
        assert!(
            chain
                .container
                .vibe_cleanup_failure_log(cleanup.id)
                .await
                .contains("Failed to start execution")
        );
        chain
            .assert_ended_with_b_held("Previous step could not start")
            .await;
    }

    #[tokio::test]
    async fn cleanup_that_runs_and_fails_holds_the_queue_from_its_exit() {
        let chain = finished_coding_turn(&[("exit 3", true)]).await;

        chain.finish_coding_turn().await;
        chain.wait_for_exit(&chain.cleanup_rows().await[0]).await;

        let [cleanup] = &chain.cleanup_rows().await[..] else {
            panic!("expected one cleanup row");
        };
        assert_eq!(cleanup.status, ExecutionProcessStatus::Failed);
        assert_eq!(cleanup.exit_code, Some(3));
        chain
            .assert_ended_with_b_held("Cleanup script failed")
            .await;
    }

    #[tokio::test]
    async fn cleanup_whose_row_cannot_be_written_ends_the_chain_and_holds_the_queue() {
        let chain = finished_coding_turn(&[("true", true)]).await;
        // The repos A ran with are gone by the time its cleanup is recorded.
        sqlx::query("DELETE FROM workspace_repos WHERE workspace_id = ?")
            .bind(chain.coding.workspace.id)
            .execute(&chain.container.db.pool)
            .await
            .unwrap();

        chain.finish_coding_turn().await;

        assert!(chain.cleanup_rows().await.is_empty());
        chain
            .assert_ended_with_b_held("Previous step could not start")
            .await;
    }

    #[tokio::test]
    async fn failed_cleanup_ends_its_chain_once_without_starting_the_rest() {
        let chain = finished_coding_turn(&[("exit 3", true), ("true", true)]).await;

        chain.finish_coding_turn().await;
        chain.wait_for_exit(&chain.cleanup_rows().await[0]).await;

        // The second cleanup never starts, so its exit can't finalize (and
        // run the queue) a second time.
        let [first] = &chain.cleanup_rows().await[..] else {
            panic!("expected only the first cleanup row");
        };
        assert_eq!(first.status, ExecutionProcessStatus::Failed);
        chain
            .assert_ended_with_b_held("Cleanup script failed")
            .await;
    }

    #[tokio::test]
    async fn later_cleanup_that_cannot_spawn_is_recorded_as_cleanup_and_holds_the_queue() {
        let chain = finished_coding_turn(&[("true", true), ("true", false)]).await;

        chain.finish_coding_turn().await;
        chain.wait_for_exit(&chain.cleanup_rows().await[0]).await;

        let [first, second] = &chain.cleanup_rows().await[..] else {
            panic!("expected both cleanup rows");
        };
        assert_eq!(first.status, ExecutionProcessStatus::Completed);
        assert_eq!(second.status, ExecutionProcessStatus::Failed);
        assert!(
            chain
                .container
                .take_exit_monitor_handle(&second.id)
                .await
                .is_none()
        );
        chain
            .assert_ended_with_b_held("Previous step could not start")
            .await;
    }
}

#[cfg(test)]
mod paused_autopilot_tests {
    use db::models::workspace::CreateWorkspace;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;

    #[tokio::test]
    async fn a_start_does_not_unpause_an_archived_autopilot() {
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(dir.path().join("db.sqlite"))
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let container = super::tests::container_on(pool.clone());
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/autopilot".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE workspaces SET autopilot = TRUE, archived = TRUE WHERE id = ?")
            .bind(workspace.id)
            .execute(&pool)
            .await
            .unwrap();
        // The caller's copy predates the pause (a queue drain, a resume).
        let stale = Workspace {
            autopilot: true,
            archived: false,
            ..workspace
        };
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: None,
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            stale.id,
        )
        .await
        .unwrap();
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                prompt: "wake up".into(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                working_dir: None,
                handoff_from: None,
                handoff_session_id: None,
                handoff_user_prompt: None,
            }),
            None,
        );

        let error = container
            .start_execution(
                &stale,
                &session,
                &action,
                &ExecutionProcessRunReason::CodingAgent,
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("paused"), "{error}");
        let row = Workspace::find_by_id(&pool, stale.id)
            .await
            .unwrap()
            .unwrap();
        assert!(row.archived);
        assert!(
            ExecutionProcess::find_by_session_id(&pool, session.id, false)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

/// A one-shot run (PR text generation) works in the real workspace, in its
/// own ephemeral session. Its exit must not finalize like a user turn: above
/// all, it must not commit the user's uncommitted work.
#[cfg(test)]
mod ephemeral_session_tests {
    use db::models::{workspace::CreateWorkspace, workspace_repo::CreateWorkspaceRepo};
    use executors::actions::script::{ScriptContext, ScriptRequest, ScriptRequestLanguage};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::{tests::SessionLogDir, *};

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    async fn fresh_db() -> (tempfile::TempDir, sqlx::SqlitePool, LocalContainerService) {
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(dir.path().join("db.sqlite"))
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let container = super::tests::container_on(pool.clone());
        (dir, pool, container)
    }

    #[tokio::test]
    async fn opencode_workspace_memory_resolves_the_current_worktree_only() {
        let (dir, pool, _) = fresh_db().await;
        let root = dir.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let mut repos = Vec::new();
        for name in ["one", "two"] {
            let source = dir.path().join(name);
            std::fs::create_dir(&source).unwrap();
            git(&source, &["init", "-q", "-b", "main"]);
            git(&source, &["commit", "-q", "--allow-empty", "-m", "init"]);
            let checkout = root.join(name);
            git(
                &source,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    "fixture",
                    checkout.to_str().unwrap(),
                ],
            );
            repos.push(Repo::find_or_create(&pool, &source, name).await.unwrap());
        }
        let git = GitService::new();
        let resolve = |repos: &[Repo], root: &Path, cwd: &Path, in_place| {
            opencode_workspace_repo(&git, repos, root, cwd, in_place).map(|repo| repo.id)
        };
        assert_eq!(resolve(&repos, &root, &root, false), None);
        assert_eq!(resolve(&repos[..1], &root, &root, false), Some(repos[0].id));
        assert_eq!(
            resolve(&repos, &root, &root.join("two"), false),
            Some(repos[1].id)
        );
        assert_eq!(
            resolve(&repos[..1], &repos[0].path, &repos[0].path, true),
            Some(repos[0].id)
        );
        assert_eq!(resolve(&repos[..1], &root, &root.join("two"), false), None);
    }

    async fn workspace_without_repos(pool: &sqlx::SqlitePool) -> Workspace {
        Workspace::create(
            pool,
            &CreateWorkspace {
                branch: "vk/oneshot".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap()
    }

    async fn session(pool: &sqlx::SqlitePool, workspace: &Workspace, ephemeral: bool) -> Session {
        let session = Session::create(
            pool,
            &CreateSession {
                executor: None,
                variant: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        if ephemeral {
            Session::mark_ephemeral(pool, session.id).await.unwrap();
        }
        session
    }

    /// Commits on the repo after a successful run finishes in a workspace
    /// with an uncommitted file.
    async fn commits_after_run(ephemeral: bool) -> String {
        let (dir, pool, container) = fresh_db().await;

        let worktree = dir.path().join("worktree");
        let repo_dir = worktree.join("repo0");
        std::fs::create_dir_all(&repo_dir).unwrap();
        git(&repo_dir, &["init", "-q", "-b", "main"]);
        git(&repo_dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
        std::fs::write(repo_dir.join("wip.txt"), "uncommitted").unwrap();

        let repo = Repo::find_or_create(&pool, &repo_dir, "repo0")
            .await
            .unwrap();
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "main".into(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        Workspace::update_container_ref(&pool, workspace.id, &worktree.to_string_lossy())
            .await
            .unwrap();
        WorkspaceRepo::create_many(
            &pool,
            workspace.id,
            &[CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: "main".into(),
            }],
        )
        .await
        .unwrap();
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: None,
                variant: None,
                name: Some("create-pr".into()),
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();
        let _logs = SessionLogDir(session.id);
        if ephemeral {
            Session::mark_ephemeral(&pool, session.id).await.unwrap();
        }

        // A script stands in for the agent: the exit monitor's finalize is the
        // same, and a successful cleanup run commits what the tree holds.
        let action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "true".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::CleanupScript,
                working_dir: Some("repo0".into()),
            }),
            None,
        );
        let workspace = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        let process = container
            .start_execution(
                &workspace,
                &session,
                &action,
                &ExecutionProcessRunReason::CleanupScript,
            )
            .await
            .unwrap();
        let monitor = container
            .take_exit_monitor_handle(&process.id)
            .await
            .unwrap();
        // Scripts run at background QoS; a loaded machine can starve them.
        tokio::time::timeout(Duration::from_secs(120), monitor)
            .await
            .unwrap()
            .unwrap();

        git(&repo_dir, &["log", "--format=%s"])
    }

    #[tokio::test]
    async fn ephemeral_session_run_leaves_uncommitted_work_alone() {
        assert_eq!(commits_after_run(true).await, "init");
    }

    /// Control: the same run in a user session does commit, so the test above
    /// is not passing for an unrelated reason.
    #[tokio::test]
    async fn user_session_run_commits_uncommitted_work() {
        assert_ne!(commits_after_run(false).await, "init");
    }

    /// The shared one-shot path (PR text, spec intake) marks its session
    /// before any run row exists, and a start that fails takes the session
    /// with it instead of leaving it in the user's workspace. A workspace with
    /// no repositories fails the start before any row or child exists.
    #[tokio::test]
    async fn oneshot_marks_its_session_and_removes_it_when_the_start_fails() {
        let (_dir, pool, container) = fresh_db().await;
        let workspace = workspace_without_repos(&pool).await;
        let config = ExecutorConfig::new(BaseCodingAgent::ClaudeCode);

        let marked = session(&pool, &workspace, false).await;
        assert!(
            container
                .start_oneshot_in_session(&workspace, &marked, config.clone(), "x".into())
                .await
                .is_err()
        );
        assert!(
            Session::find_by_id(&pool, marked.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(Session::is_ephemeral(&pool, marked.id).await.unwrap());

        assert!(
            container
                .spawn_oneshot_coding_agent(
                    &workspace,
                    config,
                    "x".into(),
                    Some("create-pr".into())
                )
                .await
                .is_err()
        );
        let left: Vec<Uuid> = Session::find_by_workspace_id(&pool, workspace.id)
            .await
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(left, [marked.id]);
    }

    /// While a one-shot run is going, the workspace's "latest session" (dev
    /// server, scripts, prompts with no session) stays the user's, and the
    /// one-shot run is never told to commit the user's work.
    #[tokio::test]
    async fn throwaway_session_is_never_latest_and_gets_no_commit_reminder() {
        let (_dir, pool, container) = fresh_db().await;
        let workspace = workspace_without_repos(&pool).await;
        let user = session(&pool, &workspace, false).await;
        let throwaway = session(&pool, &workspace, true).await;

        let latest = Session::find_latest_by_workspace_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, user.id);
        assert!(
            container
                .commit_reminder_enabled_for(&workspace, user.id)
                .await
        );
        assert!(
            !container
                .commit_reminder_enabled_for(&workspace, throwaway.id)
                .await
        );
        let quick_chat = Workspace {
            in_place: true,
            ..workspace.clone()
        };
        assert!(
            !container
                .commit_reminder_enabled_for(&quick_chat, user.id)
                .await
        );
    }

    /// After a restart, a throwaway session's orphaned run is not reported
    /// and the session is reaped once orphans are failed; a user turn
    /// orphaned beside it is still reported and kept.
    #[tokio::test]
    async fn restart_reaps_throwaway_sessions_without_reporting_them() {
        let (_dir, pool, container) = fresh_db().await;
        let workspace = workspace_without_repos(&pool).await;
        let action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "true".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::SetupScript,
                working_dir: None,
            }),
            None,
        );
        let mut runs = Vec::new();
        for ephemeral in [true, false] {
            let session = session(&pool, &workspace, ephemeral).await;
            let process = ExecutionProcess::create(
                &pool,
                &db::models::execution_process::CreateExecutionProcess {
                    session_id: session.id,
                    executor_action: action.clone(),
                    run_reason: ExecutionProcessRunReason::CodingAgent,
                },
                Uuid::new_v4(),
                &[],
            )
            .await
            .unwrap();
            runs.push((session.id, process.id));
        }
        let [(throwaway_session, throwaway_run), (user_session, user_run)] = runs[..] else {
            unreachable!()
        };

        container.cleanup_orphan_executions().await.unwrap();

        assert!(
            Session::find_by_id(&pool, throwaway_session)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            Session::find_by_id(&pool, user_session)
                .await
                .unwrap()
                .is_some()
        );
        let user_status = ExecutionProcess::find_by_id(&pool, user_run)
            .await
            .unwrap()
            .unwrap()
            .status;
        assert_eq!(user_status, ExecutionProcessStatus::Failed);
        let orphaned =
            services::services::agent_journal::list(0, &["process.orphaned".to_string()], 4000)
                .events;
        assert!(orphaned.iter().any(|e| e.execution_id == Some(user_run)));
        assert!(
            !orphaned
                .iter()
                .any(|e| e.execution_id == Some(throwaway_run))
        );
    }
}
