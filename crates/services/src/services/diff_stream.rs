use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use db::{
    DBService,
    models::{workspace::Workspace, workspace_repo::WorkspaceRepo},
};
use executors::logs::utils::ConversationPatch;
use futures::StreamExt;
use git::{Commit, GitService, GitServiceError, compute_line_change_counts};
use json_patch::Patch;
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventResult, DebouncedEvent, Debouncer, RecommendedCache, new_debouncer,
};
use sqlx::SqlitePool;
use thiserror::Error;
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_stream::wrappers::{IntervalStream, ReceiverStream};
use utils::{diff::Diff, log_msg::LogMsg};
use uuid::Uuid;

use crate::services::filesystem_watcher::{self, FilesystemWatcherError, WatcherGuard};

type SentFileStats = Arc<std::sync::RwLock<HashMap<String, (SystemTime, u64)>>>;

#[derive(Debug, Clone, Default)]
pub struct DiffStats {
    pub files_changed: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
}

/// Computes diff stats for a workspace by comparing against target branches.
pub async fn compute_diff_stats(
    pool: &SqlitePool,
    git: &GitService,
    workspace: &Workspace,
) -> Option<DiffStats> {
    compute_diff_stats_inner(pool, git, workspace, None).await
}

/// Like [`compute_diff_stats`], but reuses each worktree's last result from
/// `cache` while its files and branch tips are unchanged.
pub async fn compute_diff_stats_cached(
    pool: &SqlitePool,
    git: &GitService,
    workspace: &Workspace,
    cache: &DiffStatsCache,
) -> Option<DiffStats> {
    compute_diff_stats_inner(pool, git, workspace, Some(cache)).await
}

async fn compute_diff_stats_inner(
    pool: &SqlitePool,
    git: &GitService,
    workspace: &Workspace,
    cache: Option<&DiffStatsCache>,
) -> Option<DiffStats> {
    let container_ref = workspace.container_ref.as_ref()?;

    let workspace_repos =
        WorkspaceRepo::find_repos_with_target_branch_for_workspace(pool, workspace.id)
            .await
            .ok()?;

    let mut stats = DiffStats::default();

    for repo_with_branch in workspace_repos {
        // In-place ("quick chat") workspaces run in the repo root itself.
        let worktree_path = if workspace.in_place {
            PathBuf::from(container_ref)
        } else {
            PathBuf::from(container_ref).join(&repo_with_branch.repo.name)
        };
        // A removed worktree would only fail after the merge-base walk.
        if !tokio::fs::try_exists(&worktree_path).await.unwrap_or(false) {
            // Its watcher may be dead (inotify); a recreated one needs a new one.
            if let Some(cache) = cache {
                cache.retain(|path| path != worktree_path);
            }
            continue;
        }
        let repo_path = repo_with_branch.repo.path.clone();
        let target_branch = repo_with_branch.target_branch.clone();
        let compute = || {
            worktree_diff_stats(
                git,
                &repo_path,
                &workspace.branch,
                &target_branch,
                &worktree_path,
            )
        };

        let repo_stats = match cache {
            Some(cache) => {
                let tips = tokio::task::spawn_blocking({
                    let git = git.clone();
                    let repo_path = repo_path.clone();
                    let workspace_branch = workspace.branch.clone();
                    let target_branch = target_branch.clone();
                    move || branch_tips_key(&git, &repo_path, &workspace_branch, &target_branch)
                })
                .await;
                let Ok(Ok(tips)) = tips else { continue };
                cache.get_or_compute(&worktree_path, tips, compute).await
            }
            None => compute().await,
        };

        if let Some(repo_stats) = repo_stats {
            stats.files_changed += repo_stats.files_changed;
            stats.lines_added += repo_stats.lines_added;
            stats.lines_removed += repo_stats.lines_removed;
        }
    }

    Some(stats)
}

/// The merge-base is a function of both branch tips, and resolving two refs
/// is far cheaper than the merge-base walk (~65ms on large histories).
fn branch_tips_key(
    git: &GitService,
    repo_path: &Path,
    workspace_branch: &str,
    target_branch: &str,
) -> Result<String, GitServiceError> {
    Ok(format!(
        "{}..{}",
        git.get_branch_oid(repo_path, target_branch)?,
        git.get_branch_oid(repo_path, workspace_branch)?
    ))
}

/// Owns its inputs so the cache can finish a revalidation off the poll path.
fn worktree_diff_stats(
    git: &GitService,
    repo_path: &Path,
    workspace_branch: &str,
    target_branch: &str,
    worktree_path: &Path,
) -> impl std::future::Future<Output = Option<DiffStats>> + Send + 'static {
    let git = git.clone();
    let repo_path = repo_path.to_path_buf();
    let workspace_branch = workspace_branch.to_string();
    let target_branch = target_branch.to_string();
    let worktree_path = worktree_path.to_path_buf();
    async move {
        let (files_changed, lines_added, lines_removed) = tokio::task::spawn_blocking(move || {
            let base_commit = git.get_base_commit(&repo_path, &workspace_branch, &target_branch)?;
            git.get_diff_stats(&worktree_path, &base_commit)
        })
        .await
        .ok()?
        .ok()?;
        Some(DiffStats {
            files_changed,
            lines_added,
            lines_removed,
        })
    }
}

const DIFF_STATS_MAX_AGE: Duration = Duration::from_secs(120);

/// Per-worktree diff stats for the workspace summaries poll, keyed by the
/// branch tips that pin the merge-base. A gitignore-aware filesystem watcher
/// marks an entry dirty, so a hit costs two ref lookups instead of the
/// merge-base walk plus `git status` and diff.
///
/// ponytail: changes the watcher can't see (force-added files under ignored
/// paths, `.git/info/exclude` or global excludes, dirs that arrive populated,
/// Linux dirs past inotify's watch limit) stay cached up to
/// `DIFF_STATS_MAX_AGE`; the poll after that still gets the cached value while
/// it is revalidated in the background, so expiry never slows a poll.
/// Shorten it if that lag starts to matter.
#[derive(Default)]
pub struct DiffStatsCache {
    entries: std::sync::Mutex<HashMap<PathBuf, Arc<DiffStatsCacheEntry>>>,
    /// Watcher setup walks the worktree and restarts the FSEvents stream per
    /// watched directory (~1s on large repos); parallel setups contend badly.
    setup_turn: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct DiffStatsCacheEntry {
    dirty: Arc<AtomicBool>,
    /// A `.gitignore` changed, so the watcher's ignore rules are stale.
    rewatch: Arc<AtomicBool>,
    setup_started: AtomicBool,
    /// An expired result is being recomputed in the background.
    refreshing: AtomicBool,
    /// Held across the computation so concurrent polls compute once.
    state: tokio::sync::Mutex<DiffStatsCacheState>,
}

#[derive(Default)]
struct DiffStatsCacheState {
    /// Until the watcher is up only in-flight results are shared.
    watcher: Option<WatcherGuard>,
    cached: Option<CachedDiffStats>,
}

struct CachedDiffStats {
    key: String,
    stats: DiffStats,
    finished_at: Instant,
}

impl DiffStatsCache {
    pub async fn get_or_compute<F, Fut>(
        &self,
        worktree_path: &Path,
        key: String,
        compute: F,
    ) -> Option<DiffStats>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<DiffStats>> + Send + 'static,
    {
        let arrived = Instant::now();
        let entry = self
            .entries
            .lock()
            .unwrap()
            .entry(worktree_path.to_path_buf())
            .or_default()
            .clone();
        let mut state = entry.state.lock().await;

        if entry.rewatch.swap(false, Ordering::SeqCst) {
            state.watcher = None;
            entry.setup_started.store(false, Ordering::SeqCst);
        }
        if !entry.setup_started.swap(true, Ordering::SeqCst) {
            // Polls never wait for the watcher.
            tokio::spawn(start_watching(
                entry.clone(),
                worktree_path.to_path_buf(),
                self.setup_turn.clone(),
            ));
        }

        if let Some(cached) = &state.cached
            && cached.key == key
        {
            let unchanged = state.watcher.is_some() && !entry.dirty.load(Ordering::SeqCst);
            // A run that finished while this poll waited, or a watched
            // worktree with no change since.
            if cached.finished_at >= arrived || unchanged {
                if unchanged
                    && cached.finished_at.elapsed() >= DIFF_STATS_MAX_AGE
                    && !entry.refreshing.swap(true, Ordering::SeqCst)
                {
                    tokio::spawn(revalidate(
                        entry.clone(),
                        key,
                        compute(),
                        cached.finished_at,
                    ));
                }
                return Some(cached.stats.clone());
            }
        }

        // Clear before computing so edits made during the run re-dirty it.
        entry.dirty.store(false, Ordering::SeqCst);
        let stats = compute().await;
        state.cached = stats.clone().map(|stats| CachedDiffStats {
            key,
            stats,
            finished_at: Instant::now(),
        });
        stats
    }

    /// Drops entries (and their watchers) for worktrees `keep` rejects.
    pub fn retain(&self, keep: impl Fn(&Path) -> bool) {
        self.entries.lock().unwrap().retain(|path, _| keep(path));
    }
}

/// Replaces an expired result unless a poll recomputed it meanwhile. Leaves
/// `dirty` alone, so an edit during the run still forces a recompute.
async fn revalidate(
    entry: Arc<DiffStatsCacheEntry>,
    key: String,
    compute: impl std::future::Future<Output = Option<DiffStats>>,
    expired_at: Instant,
) {
    let stats = compute.await;
    let mut state = entry.state.lock().await;
    if let Some(stats) = stats
        && state
            .cached
            .as_ref()
            .is_some_and(|cached| cached.finished_at == expired_at)
    {
        state.cached = Some(CachedDiffStats {
            key,
            stats,
            finished_at: Instant::now(),
        });
    }
    entry.refreshing.store(false, Ordering::SeqCst);
}

async fn start_watching(
    entry: Arc<DiffStatsCacheEntry>,
    worktree_path: PathBuf,
    setup_turn: Arc<tokio::sync::Mutex<()>>,
) {
    let watcher = {
        let _turn = setup_turn.lock().await;
        watch_for_changes(&worktree_path, &entry.dirty, &entry.rewatch).await
    };
    // Turn released first: this waits out an in-flight computation, which
    // must not stall other worktrees' setups.
    let mut state = entry.state.lock().await;
    match watcher {
        Some(watcher) => {
            state.watcher = Some(watcher);
            // Earlier results were computed unwatched.
            entry.dirty.store(true, Ordering::SeqCst);
        }
        // Retry on a later poll.
        None => entry.setup_started.store(false, Ordering::SeqCst),
    }
}

async fn watch_for_changes(
    worktree_path: &Path,
    dirty: &Arc<AtomicBool>,
    rewatch: &Arc<AtomicBool>,
) -> Option<WatcherGuard> {
    let root = worktree_path.to_path_buf();
    let (debouncer, mut rx, _) =
        tokio::task::spawn_blocking(move || filesystem_watcher::async_watcher(root))
            .await
            .ok()?
            .ok()?;
    let (dirty, rewatch) = (dirty.clone(), rewatch.clone());
    // Ends when the entry (and so the debouncer feeding `rx`) is dropped.
    tokio::spawn(async move {
        while let Some(events) = rx.next().await {
            if events
                .iter()
                .flatten()
                .flat_map(|event| &event.paths)
                .any(|path| path.file_name().is_some_and(|name| name == ".gitignore"))
            {
                rewatch.store(true, Ordering::SeqCst);
            }
            dirty.store(true, Ordering::SeqCst);
        }
    });
    Some(debouncer)
}

/// Maximum cumulative diff bytes to stream before omitting content (200MB)
pub const MAX_CUMULATIVE_DIFF_BYTES: usize = 200 * 1024 * 1024;

const DIFF_STREAM_CHANNEL_CAPACITY: usize = 1000;

/// Errors that can occur during diff stream creation and operation
#[derive(Error, Debug)]
pub enum DiffStreamError {
    #[error("Git service error: {0}")]
    GitService(#[from] GitServiceError),
    #[error("Filesystem watcher error: {0}")]
    FilesystemWatcher(#[from] FilesystemWatcherError),
    #[error("Task join error: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("Notify error: {0}")]
    Notify(#[from] notify::Error),
}

/// Diff stream that owns the filesystem watcher task.
/// When this stream is dropped, the watcher is automatically cleaned up.
pub struct DiffStreamHandle {
    stream: futures::stream::BoxStream<'static, Result<LogMsg, io::Error>>,
    _watcher_task: Option<JoinHandle<()>>,
}

impl futures::Stream for DiffStreamHandle {
    type Item = Result<LogMsg, io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        // Delegate to inner stream.
        std::pin::Pin::new(&mut self.stream).poll_next(cx)
    }
}

impl Drop for DiffStreamHandle {
    fn drop(&mut self) {
        if let Some(handle) = self._watcher_task.take() {
            handle.abort();
        }
    }
}

impl DiffStreamHandle {
    /// Create a new DiffStreamHandle from a boxed stream and optional watcher task.
    pub fn new(
        stream: futures::stream::BoxStream<'static, Result<LogMsg, io::Error>>,
        watcher_task: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            stream,
            _watcher_task: watcher_task,
        }
    }
}

#[derive(Clone)]
pub struct DiffStreamArgs {
    pub git_service: GitService,
    pub db: DBService,
    pub workspace_id: Uuid,
    pub repo_id: Uuid,
    pub repo_path: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub target_branch: String,
    pub base_commit: Commit,
    pub stats_only: bool,
    pub path_prefix: Option<String>,
}

struct DiffStreamManager {
    args: DiffStreamArgs,
    tx: mpsc::Sender<Result<LogMsg, io::Error>>,
    cumulative: Arc<AtomicUsize>,
    known_paths: Arc<std::sync::RwLock<HashSet<String>>>,
    sent_file_stats: SentFileStats,
    current_base_commit: Commit,
    current_target_branch: String,
    last_head_commit: Option<Commit>,
    reconcile_cycle: u8,
    base_lookup_error_logged: bool,
    needs_post_reset_discovery: bool,
    pending_reset_since: Option<tokio::time::Instant>,
}

enum DiffEvent {
    Filesystem(DebounceEventResult),
    GitStateChange,
    CheckTarget,
    Reconcile,
    DebouncedReset,
}

pub async fn create(args: DiffStreamArgs) -> Result<DiffStreamHandle, DiffStreamError> {
    let (tx, rx) = mpsc::channel::<Result<LogMsg, io::Error>>(DIFF_STREAM_CHANNEL_CAPACITY);
    let manager_args = args.clone();

    let watcher_task = tokio::spawn(async move {
        let mut manager = DiffStreamManager::new(manager_args, tx);
        if let Err(e) = manager.run().await {
            tracing::warn!("Diff stream ended: {e}");
            let _ = manager.tx.send(Err(io::Error::other(e.to_string()))).await;
        }
    });

    Ok(DiffStreamHandle::new(
        ReceiverStream::new(rx).boxed(),
        Some(watcher_task),
    ))
}

impl DiffStreamManager {
    fn new(args: DiffStreamArgs, tx: mpsc::Sender<Result<LogMsg, io::Error>>) -> Self {
        Self {
            current_base_commit: args.base_commit.clone(),
            current_target_branch: args.target_branch.clone(),
            args,
            tx,
            cumulative: Arc::new(AtomicUsize::new(0)),
            known_paths: Arc::new(std::sync::RwLock::new(HashSet::new())),
            sent_file_stats: Arc::new(std::sync::RwLock::new(HashMap::new())),
            last_head_commit: None,
            reconcile_cycle: 0,
            base_lookup_error_logged: false,
            needs_post_reset_discovery: false,
            pending_reset_since: None,
        }
    }

    async fn run(&mut self) -> Result<(), DiffStreamError> {
        self.reset_stream().await?;
        self.last_head_commit = self.resolve_head_commit().await;
        // Send Ready once the initial snapshot has been pushed.
        let _ready_error = self.tx.send(Ok(LogMsg::Ready)).await;

        let (fs_debouncer, mut fs_rx, canonical_worktree) =
            filesystem_watcher::async_watcher(self.args.worktree_path.clone())
                .map_err(|e| io::Error::other(e.to_string()))?;
        let _fs_guard = fs_debouncer;

        let (git_debouncer, mut git_rx) =
            match setup_git_watcher(&self.args.git_service, &self.args.worktree_path) {
                Some((d, rx)) => (Some(d), Some(rx)),
                None => (None, None),
            };
        let _git_guard = git_debouncer.map(|d| WatcherGuard(Some(d)));

        let mut target_interval =
            IntervalStream::new(tokio::time::interval(Duration::from_secs(1)));
        let mut reconcile_interval =
            IntervalStream::new(tokio::time::interval(Duration::from_secs(5)));

        loop {
            let event = tokio::select! {
                Some(res) = fs_rx.next() => DiffEvent::Filesystem(res),
                Ok(()) = async {
                    match git_rx.as_mut() {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending().await,
                    }
                } => DiffEvent::GitStateChange,
                _ = target_interval.next() => DiffEvent::CheckTarget,
                _ = reconcile_interval.next() => DiffEvent::Reconcile,
                _ = async {
                    match self.pending_reset_since {
                        Some(since) => tokio::time::sleep_until(since + Duration::from_secs(1)).await,
                        None => std::future::pending().await,
                    }
                } => DiffEvent::DebouncedReset,
                else => break,
            };

            match event {
                DiffEvent::Filesystem(res) => match res {
                    Ok(events) => {
                        if let Err(e) = self.handle_fs_events(events, &canonical_worktree).await {
                            tracing::warn!(
                                "FS event processing failed, reconcile will catch up: {e}"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::error!("Filesystem watcher error: {e:?}");
                        return Err(io::Error::other(format!("{e:?}")).into());
                    }
                },
                DiffEvent::GitStateChange => {
                    self.handle_git_state_change().await?;
                }
                DiffEvent::CheckTarget => {
                    self.handle_target_check().await?;
                }
                DiffEvent::Reconcile => {
                    if let Err(e) = self.handle_reconcile().await {
                        // If the worktree directory has been removed (expired
                        // workspace cleanup or workspace deletion), reconcile can
                        // never recover. End the stream instead of retrying
                        // `git diff` against a missing path every 5s forever.
                        if self.worktree_removed().await {
                            tracing::info!(
                                "Worktree {} no longer exists; ending diff stream",
                                self.args.worktree_path.display()
                            );
                            break;
                        }
                        tracing::warn!("Reconcile failed: {e}");
                    }
                }
                DiffEvent::DebouncedReset => {
                    if let Some(new_base) = self
                        .recompute_base_commit(&self.current_target_branch)
                        .await
                    {
                        self.current_base_commit = new_base;
                    }
                    self.last_head_commit = self.resolve_head_commit().await;
                    self.reset_stream().await?;
                }
            }
        }
        Ok(())
    }

    async fn send_patch(&self, patch: Patch) -> Result<bool, DiffStreamError> {
        if patch.0.is_empty() {
            return Ok(true);
        }
        Ok(self.tx.send(Ok(LogMsg::JsonPatch(patch))).await.is_ok())
    }

    async fn reset_stream(&mut self) -> Result<(), DiffStreamError> {
        self.needs_post_reset_discovery = true;
        self.pending_reset_since = None;
        self.cumulative.store(0, Ordering::Relaxed);
        self.sent_file_stats.write().unwrap().clear();
        self.known_paths.write().unwrap().clear();

        let diffs = self.fetch_diffs().await?;
        let mut entries = HashMap::new();

        for mut diff in diffs {
            let raw_path = GitService::diff_path(&diff);
            self.known_paths.write().unwrap().insert(raw_path.clone());

            let abs = self.args.worktree_path.join(&raw_path);
            if let Ok(meta) = std::fs::metadata(&abs)
                && let Ok(mtime) = meta.modified()
            {
                self.sent_file_stats
                    .write()
                    .unwrap()
                    .insert(raw_path.clone(), (mtime, meta.len()));
            }

            if let Some(old) = diff.old_path {
                diff.old_path = Some(prefix_path(old, self.args.path_prefix.as_deref()));
            }
            if let Some(new) = diff.new_path {
                diff.new_path = Some(prefix_path(new, self.args.path_prefix.as_deref()));
            }
            diff.repo_id = Some(self.args.repo_id);

            entries.insert(raw_path, diff);
        }

        let repo_key = self.repo_key();
        let patch = ConversationPatch::replace_repo_diffs(&repo_key, entries);
        self.send_patch(patch).await?;

        Ok(())
    }

    async fn fetch_diffs(&self) -> Result<Vec<Diff>, DiffStreamError> {
        let git = self.args.git_service.clone();
        let worktree = self.args.worktree_path.clone();
        let base = self.current_base_commit.clone();
        let stats_only = self.args.stats_only;
        let cumulative = self.cumulative.clone();

        tokio::task::spawn_blocking(move || {
            let diffs = git.get_diffs(&worktree, &base, None)?;
            let mut processed_diffs = Vec::with_capacity(diffs.len());
            for mut diff in diffs {
                apply_stream_omit_policy(&mut diff, &cumulative, stats_only);
                processed_diffs.push(diff);
            }
            Ok(processed_diffs)
        })
        .await?
    }

    async fn handle_fs_events(
        &self,
        events: Vec<DebouncedEvent>,
        canonical_worktree: &Path,
    ) -> Result<(), DiffStreamError> {
        let changed_paths =
            extract_changed_paths(&events, canonical_worktree, &self.args.worktree_path);

        if changed_paths.is_empty() {
            return Ok(());
        }

        let git = self.args.git_service.clone();
        let worktree = self.args.worktree_path.clone();
        let base = self.current_base_commit.clone();
        let cumulative = self.cumulative.clone();
        let known_paths = self.known_paths.clone();
        let sent_file_stats = self.sent_file_stats.clone();
        let stats_only = self.args.stats_only;
        let prefix = self.args.path_prefix.clone();
        let repo_id = self.args.repo_id;

        let patch = tokio::task::spawn_blocking(move || {
            process_file_changes(
                &git,
                &worktree,
                &base,
                &changed_paths,
                &cumulative,
                &known_paths,
                &sent_file_stats,
                stats_only,
                prefix.as_deref(),
                repo_id,
            )
        })
        .await??;

        self.send_patch(patch).await?;
        Ok(())
    }

    async fn handle_git_state_change(&mut self) -> Result<(), DiffStreamError> {
        if self.is_child_of_current_head().await {
            return Ok(()); // Simple commit — reconcile handles via forced discovery
        }
        // Non-commit (checkout/reset/rebase) — debounce reset to batch rapid HEAD changes
        self.pending_reset_since = Some(tokio::time::Instant::now());
        Ok(())
    }

    async fn is_child_of_current_head(&self) -> bool {
        let Some(ref last) = self.last_head_commit else {
            return false;
        };
        let git = self.args.git_service.clone();
        let wt = self.args.worktree_path.clone();
        let last_oid = last.as_oid();
        tokio::task::spawn_blocking(move || git.is_head_child_of(&wt, last_oid))
            .await
            .ok()
            .unwrap_or(false)
    }

    async fn handle_target_check(&mut self) -> Result<(), DiffStreamError> {
        let Ok(Some(repo)) = WorkspaceRepo::find_by_workspace_and_repo_id(
            &self.args.db.pool,
            self.args.workspace_id,
            self.args.repo_id,
        )
        .await
        else {
            return Ok(());
        };

        if repo.target_branch != self.current_target_branch
            && let Some(new_base) = self.recompute_base_commit(&repo.target_branch).await
        {
            self.current_target_branch = repo.target_branch;
            self.current_base_commit = new_base;
            self.reset_stream().await?;
        }
        Ok(())
    }

    async fn handle_reconcile(&mut self) -> Result<(), DiffStreamError> {
        // Skip reconciliation if a debounced reset is pending — it will handle the full reset
        if self.pending_reset_since.is_some() {
            return Ok(());
        }

        let current_head = self.resolve_head_commit().await;
        let head_changed = match (&current_head, &self.last_head_commit) {
            (Some(a), Some(b)) => a.as_oid() != b.as_oid(),
            (None, None) => false,
            _ => true,
        };

        // Every cycle, not just on a HEAD change: merging the branch into its
        // target moves the merge base while the worktree's HEAD stays put.
        let new_base = self
            .recompute_base_commit(&self.current_target_branch)
            .await;

        if new_base.is_some() && self.base_lookup_error_logged {
            tracing::info!("Base commit lookup recovered");
            self.base_lookup_error_logged = false;
        }

        match new_base {
            Some(base) if base.as_oid() != self.current_base_commit.as_oid() => {
                self.last_head_commit = current_head;
                self.current_base_commit = base;
                self.reset_stream().await?;
                return Ok(());
            }
            Some(_) if head_changed => {
                // Check parent BEFORE updating last_head_commit
                let is_commit = self.is_child_of_current_head().await;
                self.last_head_commit = current_head;

                if !is_commit {
                    self.reset_stream().await?;
                    return Ok(());
                }
            }
            Some(_) => {}
            None => {
                if !self.base_lookup_error_logged {
                    tracing::error!("Failed to recompute base commit, will keep retrying");
                    self.base_lookup_error_logged = true;
                }
            }
        }

        let force_discovery = head_changed;

        let known: HashSet<String> = self.known_paths.read().unwrap().clone();
        let worktree_for_stat = self.args.worktree_path.clone();
        let sent_stats = self.sent_file_stats.clone();

        let stat_changed: Vec<String> = tokio::task::spawn_blocking(move || {
            let stats_guard = sent_stats.read().unwrap();
            known
                .iter()
                .filter(|path| {
                    let abs = worktree_for_stat.join(path);
                    let cur = std::fs::metadata(&abs)
                        .ok()
                        .and_then(|m| m.modified().ok().map(|mt| (mt, m.len())));
                    match (cur, stats_guard.get(path.as_str())) {
                        (Some(c), Some(p)) => c != *p,
                        (None, Some(_)) => true,
                        (Some(_), None) => true,
                        (None, None) => false,
                    }
                })
                .cloned()
                .collect()
        })
        .await?;

        self.reconcile_cycle = self.reconcile_cycle.wrapping_add(1);
        let run_discovery = force_discovery
            || self.needs_post_reset_discovery
            || !stat_changed.is_empty()
            || self.reconcile_cycle.is_multiple_of(6);

        if stat_changed.is_empty() && !run_discovery {
            return Ok(());
        }

        let git = self.args.git_service.clone();
        let wt = self.args.worktree_path.clone();
        let base = self.current_base_commit.clone();
        let fresh_paths =
            tokio::task::spawn_blocking(move || git.get_diff_file_paths(&wt, &base)).await??;
        self.needs_post_reset_discovery = false;

        // Batch remove ops
        let removed: Vec<String> = self
            .known_paths
            .read()
            .unwrap()
            .difference(&fresh_paths)
            .cloned()
            .collect();
        if !removed.is_empty() {
            let repo_key = self.repo_key();
            let mut ops = Vec::new();
            for path in &removed {
                let patch = ConversationPatch::remove_repo_diff(&repo_key, path);
                ops.extend(patch.0);
                self.known_paths.write().unwrap().remove(path);
                self.sent_file_stats.write().unwrap().remove(path);
            }
            self.send_patch(Patch(ops)).await?;
        }

        let new_files: Vec<String> = fresh_paths
            .difference(&self.known_paths.read().unwrap())
            .cloned()
            .collect();
        let mut paths_to_diff: Vec<String> = stat_changed
            .into_iter()
            .filter(|p| fresh_paths.contains(p))
            .collect();
        paths_to_diff.extend(new_files);

        if !paths_to_diff.is_empty() {
            self.rediff_paths(&paths_to_diff).await?;
        }

        Ok(())
    }

    async fn rediff_paths(&self, paths: &[String]) -> Result<(), DiffStreamError> {
        let git = self.args.git_service.clone();
        let worktree = self.args.worktree_path.clone();
        let base = self.current_base_commit.clone();
        let cumulative = self.cumulative.clone();
        let known_paths = self.known_paths.clone();
        let sent_file_stats = self.sent_file_stats.clone();
        let stats_only = self.args.stats_only;
        let prefix = self.args.path_prefix.clone();
        let repo_id = self.args.repo_id;
        let paths = paths.to_vec();

        let patch = tokio::task::spawn_blocking(move || {
            process_file_changes(
                &git,
                &worktree,
                &base,
                &paths,
                &cumulative,
                &known_paths,
                &sent_file_stats,
                stats_only,
                prefix.as_deref(),
                repo_id,
            )
        })
        .await??;

        self.send_patch(patch).await?;
        Ok(())
    }

    async fn recompute_base_commit(&self, target_branch: &str) -> Option<Commit> {
        let git = self.args.git_service.clone();
        let repo_path = self.args.repo_path.clone();
        let branch = self.args.branch.clone();
        let target = target_branch.to_string();

        tokio::task::spawn_blocking(move || git.get_base_commit(&repo_path, &branch, &target).ok())
            .await
            .ok()
            .flatten()
    }

    async fn resolve_head_commit(&self) -> Option<Commit> {
        let git = self.args.git_service.clone();
        let wt = self.args.worktree_path.clone();
        tokio::task::spawn_blocking(move || git.get_head_commit(&wt))
            .await
            .ok()
            .flatten()
    }

    /// Returns `true` if the worktree directory has been removed from disk.
    ///
    /// When a workspace is cleaned up (expired) or deleted, its worktree is
    /// removed out from under this stream. Detecting that lets the stream
    /// self-terminate instead of retrying `git diff` against a missing path.
    async fn worktree_removed(&self) -> bool {
        let wt = self.args.worktree_path.clone();
        tokio::task::spawn_blocking(move || !wt.exists())
            .await
            .unwrap_or(false)
    }

    fn repo_key(&self) -> String {
        self.args
            .path_prefix
            .clone()
            .unwrap_or_else(|| "_".to_string())
    }
}

fn prefix_path(path: String, prefix: Option<&str>) -> String {
    match prefix {
        Some(p) => format!("{p}/{path}"),
        None => path,
    }
}

pub fn apply_stream_omit_policy(diff: &mut Diff, sent_bytes: &Arc<AtomicUsize>, stats_only: bool) {
    if stats_only {
        omit_diff_contents(diff);
        return;
    }

    let mut size = 0usize;
    if let Some(ref s) = diff.old_content {
        size += s.len();
    }
    if let Some(ref s) = diff.new_content {
        size += s.len();
    }

    if size == 0 {
        return;
    }

    let current = sent_bytes.load(Ordering::Relaxed);
    if current.saturating_add(size) > MAX_CUMULATIVE_DIFF_BYTES {
        omit_diff_contents(diff);
    } else {
        let _ = sent_bytes.fetch_add(size, Ordering::Relaxed);
    }
}

fn omit_diff_contents(diff: &mut Diff) {
    if diff.additions.is_none()
        && diff.deletions.is_none()
        && (diff.old_content.is_some() || diff.new_content.is_some())
    {
        let old = diff.old_content.as_deref().unwrap_or("");
        let new = diff.new_content.as_deref().unwrap_or("");
        let (add, del) = compute_line_change_counts(old, new);
        diff.additions = Some(add);
        diff.deletions = Some(del);
    }

    diff.old_content = None;
    diff.new_content = None;
    diff.content_omitted = true;
}

fn extract_changed_paths(
    events: &[DebouncedEvent],
    canonical_worktree_path: &Path,
    worktree_path: &Path,
) -> Vec<String> {
    events
        .iter()
        .flat_map(|event| &event.paths)
        .filter_map(|path| {
            path.strip_prefix(canonical_worktree_path)
                .or_else(|_| path.strip_prefix(worktree_path))
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .filter(|s| !s.is_empty())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn process_file_changes(
    git_service: &GitService,
    worktree_path: &Path,
    base_commit: &Commit,
    changed_paths: &[String],
    cumulative_bytes: &Arc<AtomicUsize>,
    known_paths: &Arc<std::sync::RwLock<HashSet<String>>>,
    sent_file_stats: &SentFileStats,
    stats_only: bool,
    path_prefix: Option<&str>,
    repo_id: Uuid,
) -> Result<Patch, DiffStreamError> {
    let path_filter: Vec<&str> = changed_paths.iter().map(|s| s.as_str()).collect();
    let current_diffs = git_service.get_diffs(worktree_path, base_commit, Some(&path_filter))?;

    let mut ops = Vec::new();
    let mut files_with_diffs = HashSet::new();

    for mut diff in current_diffs {
        let raw_file_path = GitService::diff_path(&diff);
        files_with_diffs.insert(raw_file_path.clone());
        known_paths.write().unwrap().insert(raw_file_path.clone());

        let abs = worktree_path.join(&raw_file_path);
        if let Ok(meta) = std::fs::metadata(&abs)
            && let Ok(mtime) = meta.modified()
        {
            sent_file_stats
                .write()
                .unwrap()
                .insert(raw_file_path.clone(), (mtime, meta.len()));
        }

        apply_stream_omit_policy(&mut diff, cumulative_bytes, stats_only);

        if let Some(old) = diff.old_path {
            diff.old_path = Some(prefix_path(old, path_prefix));
        }
        if let Some(new) = diff.new_path {
            diff.new_path = Some(prefix_path(new, path_prefix));
        }
        diff.repo_id = Some(repo_id);

        let repo_key = path_prefix.unwrap_or("_");
        let patch = ConversationPatch::add_repo_diff(repo_key, &raw_file_path, diff);
        ops.extend(patch.0);
    }

    for changed_path in changed_paths {
        if !files_with_diffs.contains(changed_path) {
            let repo_key = path_prefix.unwrap_or("_");
            let patch = ConversationPatch::remove_repo_diff(repo_key, changed_path);
            ops.extend(patch.0);
            known_paths.write().unwrap().remove(changed_path);
            sent_file_stats.write().unwrap().remove(changed_path);
        }
    }

    Ok(Patch(ops))
}

/// Watches `.git/HEAD` and `.git/logs/HEAD` for changes.
/// Correctly resolves gitdir even for worktrees.
fn setup_git_watcher(
    git: &GitService,
    worktree_path: &Path,
) -> Option<(
    Debouncer<RecommendedWatcher, RecommendedCache>,
    tokio::sync::watch::Receiver<()>,
)> {
    let Ok(gitdir) = git.get_git_dir(worktree_path) else {
        tracing::warn!(
            "Failed to open git repo at {:?}, git events will be ignored",
            worktree_path
        );
        return None;
    };

    // For worktrees, gitdir points to the actual gitdir (e.g. `.git/worktrees/name` or `.git/`).
    let paths_to_watch = vec![gitdir.join("HEAD"), gitdir.join("logs").join("HEAD")];

    let (tx, rx) = tokio::sync::watch::channel(());

    // Use a short debounce because git operations often touch both files in quick succession.
    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        None,
        move |res: DebounceEventResult| {
            if res.is_ok() {
                let _ = tx.send(());
            }
        },
    )
    .ok()?;

    let mut watched_any = false;
    for path in paths_to_watch {
        if path.exists() {
            if let Err(e) = debouncer.watch(&path, RecursiveMode::NonRecursive) {
                tracing::debug!("Failed to watch git path {:?}: {}", path, e);
            } else {
                watched_any = true;
            }
        }
    }

    if !watched_any {
        return None;
    }

    Some((debouncer, rx))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("failed to spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Builds a repo with one commit on `main` plus a linked worktree on
    /// `feature`. Returns the tempdir guard along with the repo and worktree
    /// paths.
    fn setup_repo_with_worktree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_path).unwrap();

        git(&repo_path, &["init", "-b", "main"]);
        git(&repo_path, &["config", "user.email", "test@example.com"]);
        git(&repo_path, &["config", "user.name", "Test"]);
        std::fs::write(repo_path.join("a.txt"), "hello\n").unwrap();
        git(&repo_path, &["add", "."]);
        git(&repo_path, &["commit", "-m", "init"]);

        let worktree_path = tmp.path().join("wt");
        git(
            &repo_path,
            &[
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "-b",
                "feature",
            ],
        );

        (tmp, repo_path, worktree_path)
    }

    /// A worktree removed mid-stream (expired-workspace cleanup or workspace
    /// deletion) must be detected so the run loop terminates instead of
    /// retrying `git diff` against the missing path forever.
    #[tokio::test]
    async fn reconcile_terminates_when_worktree_removed() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let git_service = GitService::new();
        let base_commit = git_service
            .get_head_commit(&worktree_path)
            .expect("worktree HEAD");

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (tx, _rx) = mpsc::channel(DIFF_STREAM_CHANNEL_CAPACITY);
        let args = DiffStreamArgs {
            git_service,
            db: DBService { pool },
            workspace_id: Uuid::new_v4(),
            repo_id: Uuid::new_v4(),
            repo_path,
            worktree_path: worktree_path.clone(),
            branch: "feature".to_string(),
            target_branch: "main".to_string(),
            base_commit,
            stats_only: false,
            path_prefix: None,
        };
        let mut manager = DiffStreamManager::new(args, tx);
        manager.last_head_commit = manager.resolve_head_commit().await;

        // While the worktree exists, reconcile succeeds and is not flagged.
        assert!(!manager.worktree_removed().await);
        manager
            .handle_reconcile()
            .await
            .expect("reconcile succeeds while worktree is present");

        // Simulate expired-workspace cleanup / workspace deletion.
        std::fs::remove_dir_all(&worktree_path).unwrap();

        // The run loop breaks on this, and reconcile can no longer succeed.
        assert!(manager.worktree_removed().await);
        assert!(manager.handle_reconcile().await.is_err());
    }

    /// Fast-forwarding the target onto the branch moves the merge base without
    /// touching the worktree's HEAD, so the merged files must leave the list.
    #[tokio::test]
    async fn reconcile_drops_files_merged_into_the_target() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let git_service = GitService::new();
        let base_commit = git_service.get_head_commit(&worktree_path).unwrap();
        std::fs::write(worktree_path.join("a.txt"), "changed\n").unwrap();
        git(&worktree_path, &["commit", "-am", "change"]);

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (tx, _rx) = mpsc::channel(DIFF_STREAM_CHANNEL_CAPACITY);
        let args = DiffStreamArgs {
            git_service,
            db: DBService { pool },
            workspace_id: Uuid::new_v4(),
            repo_id: Uuid::new_v4(),
            repo_path: repo_path.clone(),
            worktree_path,
            branch: "feature".to_string(),
            target_branch: "main".to_string(),
            base_commit,
            stats_only: true,
            path_prefix: None,
        };
        let mut manager = DiffStreamManager::new(args, tx);
        manager.reset_stream().await.unwrap();
        manager.last_head_commit = manager.resolve_head_commit().await;
        assert!(manager.known_paths.read().unwrap().contains("a.txt"));

        git(&repo_path, &["merge", "--ff-only", "feature"]);
        manager.handle_reconcile().await.unwrap();
        assert!(manager.known_paths.read().unwrap().is_empty());
    }

    /// Runs the real summaries computation for the `feature` worktree against
    /// `main` through the cache, counting how often it actually ran.
    async fn cached_stats(
        cache: &DiffStatsCache,
        repo_path: &Path,
        worktree_path: &Path,
        runs: &AtomicUsize,
    ) -> DiffStats {
        let git_service = GitService::new();
        let key = branch_tips_key(&git_service, repo_path, "feature", "main").unwrap();
        cache
            .get_or_compute(worktree_path, key, || {
                runs.fetch_add(1, Ordering::SeqCst);
                worktree_diff_stats(&git_service, repo_path, "feature", "main", worktree_path)
            })
            .await
            .expect("diff stats")
    }

    /// Lets watcher events from setup (FSEvents can replay recent writes)
    /// land, so later assertions only see the changes the test makes.
    async fn settle(
        cache: &DiffStatsCache,
        repo_path: &Path,
        worktree_path: &Path,
        runs: &AtomicUsize,
    ) {
        cached_stats(cache, repo_path, worktree_path, runs).await;
        // Watcher setup runs asynchronously and may take longer than a fixed
        // sleep when the full suite is busy. Do not test cache hits until it
        // has actually installed the watcher.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let entry = cache.entries.lock().unwrap()[worktree_path].clone();
            if entry.state.lock().await.watcher.is_some() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watcher did not start"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        cached_stats(cache, repo_path, worktree_path, runs).await;
    }

    #[tokio::test]
    async fn diff_stats_cache_hits_until_a_file_changes() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);

        std::fs::write(worktree_path.join("a.txt"), "hello\nworld\n").unwrap();
        settle(&cache, &repo_path, &worktree_path, &runs).await;

        let before = runs.load(Ordering::SeqCst);
        let stats = cached_stats(&cache, &repo_path, &worktree_path, &runs).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            before,
            "unchanged worktree hits"
        );
        assert_eq!((stats.files_changed, stats.lines_added), (1, 1));

        std::fs::write(worktree_path.join("a.txt"), "hello\nworld\nagain\n").unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let stats = cached_stats(&cache, &repo_path, &worktree_path, &runs).await;
            if stats.lines_added == 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "edit never invalidated"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn diff_stats_cache_ignores_gitignored_writes() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        std::fs::write(worktree_path.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir(worktree_path.join("build")).unwrap();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        settle(&cache, &repo_path, &worktree_path, &runs).await;

        let before = runs.load(Ordering::SeqCst);
        std::fs::write(worktree_path.join("build/out.txt"), "artifact\n").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        cached_stats(&cache, &repo_path, &worktree_path, &runs).await;
        assert_eq!(runs.load(Ordering::SeqCst), before);
    }

    /// Polls through the cache until `files_changed` reaches `expected`.
    async fn wait_for_files_changed(
        cache: &DiffStatsCache,
        repo_path: &Path,
        worktree_path: &Path,
        runs: &AtomicUsize,
        expected: usize,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let stats = cached_stats(cache, repo_path, worktree_path, runs).await;
            if stats.files_changed == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "stuck at {} files, expected {expected}",
                stats.files_changed
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Atomic writes rename an ignored temp file over a tracked one; the
    /// watcher reports that as one event naming both paths.
    #[tokio::test]
    async fn diff_stats_cache_sees_renames_from_ignored_paths() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        std::fs::write(worktree_path.join(".gitignore"), "*.tmp\n").unwrap();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        settle(&cache, &repo_path, &worktree_path, &runs).await;
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 1).await;

        std::fs::write(worktree_path.join("a.tmp"), "rewritten\n").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        std::fs::rename(worktree_path.join("a.tmp"), worktree_path.join("a.txt")).unwrap();
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 2).await;
    }

    #[tokio::test]
    async fn diff_stats_cache_sees_tracked_files_moved_into_ignored_paths() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        std::fs::write(worktree_path.join(".gitignore"), "*.tmp\n").unwrap();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        settle(&cache, &repo_path, &worktree_path, &runs).await;
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 1).await;

        std::fs::rename(worktree_path.join("a.txt"), worktree_path.join("a.tmp")).unwrap();
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 2).await;
    }

    #[tokio::test]
    async fn diff_stats_cache_follows_gitignore_edits() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        std::fs::write(worktree_path.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir(worktree_path.join("build")).unwrap();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        settle(&cache, &repo_path, &worktree_path, &runs).await;
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 1).await;

        // Un-ignore build/, let that edit land, then write into it.
        std::fs::write(worktree_path.join(".gitignore"), "dist/\n").unwrap();
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 1).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        cached_stats(&cache, &repo_path, &worktree_path, &runs).await;
        std::fs::write(worktree_path.join("build/new.txt"), "now tracked\n").unwrap();
        wait_for_files_changed(&cache, &repo_path, &worktree_path, &runs, 2).await;
    }

    #[tokio::test]
    async fn diff_stats_cache_misses_when_a_branch_moves_and_computes_once() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        settle(&cache, &repo_path, &worktree_path, &runs).await;

        std::fs::write(repo_path.join("b.txt"), "main\n").unwrap();
        git(&repo_path, &["add", "."]);
        git(&repo_path, &["commit", "-m", "main moves"]);

        // Two concurrent polls after the target moved share one computation.
        let before = runs.load(Ordering::SeqCst);
        tokio::join!(
            cached_stats(&cache, &repo_path, &worktree_path, &runs),
            cached_stats(&cache, &repo_path, &worktree_path, &runs),
        );
        assert_eq!(runs.load(Ordering::SeqCst), before + 1);
    }

    #[tokio::test]
    async fn diff_stats_cache_shares_runs_before_the_watcher_is_up() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);

        tokio::join!(
            cached_stats(&cache, &repo_path, &worktree_path, &runs),
            cached_stats(&cache, &repo_path, &worktree_path, &runs),
            cached_stats(&cache, &repo_path, &worktree_path, &runs),
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn diff_stats_cache_retain_drops_entries() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        cached_stats(&cache, &repo_path, &worktree_path, &runs).await;

        cache.retain(|path| path != worktree_path);
        assert!(cache.entries.lock().unwrap().is_empty());
    }

    /// An expired entry is served as-is while one background run refreshes
    /// it, so max-age never puts git work on the poll path.
    #[tokio::test]
    async fn diff_stats_cache_revalidates_expired_entries_in_the_background() {
        let (_tmp, repo_path, worktree_path) = setup_repo_with_worktree();
        let cache = DiffStatsCache::default();
        let runs = AtomicUsize::new(0);
        std::fs::write(worktree_path.join("a.txt"), "hello\nworld\n").unwrap();
        settle(&cache, &repo_path, &worktree_path, &runs).await;

        // An edit the watcher missed, on an entry past its max age.
        std::fs::write(worktree_path.join("a.txt"), "hello\nworld\nagain\n").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let entry = cache.entries.lock().unwrap()[&worktree_path].clone();
        entry.dirty.store(false, Ordering::SeqCst);
        entry
            .state
            .lock()
            .await
            .cached
            .as_mut()
            .unwrap()
            .finished_at = Instant::now()
            .checked_sub(DIFF_STATS_MAX_AGE + Duration::from_secs(1))
            .unwrap();

        let before = runs.load(Ordering::SeqCst);
        let stale = cached_stats(&cache, &repo_path, &worktree_path, &runs).await;
        assert_eq!(stale.lines_added, 1, "served without waiting for git");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while cached_stats(&cache, &repo_path, &worktree_path, &runs)
            .await
            .lines_added
            != 2
        {
            assert!(tokio::time::Instant::now() < deadline, "never revalidated");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            before + 1,
            "one background run"
        );
    }

    #[tokio::test]
    async fn in_place_diff_stats_count_uncommitted_changes_in_the_checkout() {
        use db::models::{
            repo::Repo, workspace::CreateWorkspace, workspace_repo::CreateWorkspaceRepo,
        };

        let (_tmp, repo_path, _worktree_path) = setup_repo_with_worktree();
        std::fs::write(repo_path.join("a.txt"), "hello\nworld\n").unwrap();
        std::fs::write(repo_path.join("new.txt"), "x\ny\n").unwrap();

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let repo = Repo::find_or_create(&pool, &repo_path, "repo")
            .await
            .unwrap();
        let workspace = Workspace::create_in_place(
            &pool,
            &CreateWorkspace {
                branch: "main".to_string(),
                name: None,
            },
            Uuid::new_v4(),
            repo_path.to_str().unwrap(),
            false,
        )
        .await
        .unwrap();
        WorkspaceRepo::create_many(
            &pool,
            workspace.id,
            &[CreateWorkspaceRepo {
                repo_id: repo.id,
                target_branch: "main".to_string(),
            }],
        )
        .await
        .unwrap();

        let stats = compute_diff_stats(&pool, &GitService::new(), &workspace)
            .await
            .unwrap();
        assert_eq!(
            (stats.files_changed, stats.lines_added, stats.lines_removed),
            (2, 3, 0)
        );
    }
}
