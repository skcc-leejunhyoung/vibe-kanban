use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use api_types::{PullRequestStatus, UpsertPullRequestRequest};
use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::HeaderMap,
    middleware::from_fn,
    response::Json as ResponseJson,
    routing::{get, post},
};
use db::models::{
    execution_process::{ExecutionProcess, ExecutionProcessRunReason, ExecutionProcessStatus},
    merge::{Merge, MergeStatus},
    pull_request::PullRequest,
    repo::{Repo, RepoError},
    requests::PrReviewInput,
    session::{CreateSession, Session},
    workspace::{CreateWorkspace, Workspace},
    workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
};
use deployment::Deployment;
use executors::{
    actions::ExecutorAction,
    logs::{
        NormalizedEntryError, NormalizedEntryType,
        utils::patch::extract_normalized_entry_from_patch,
    },
    model_selector::PermissionPolicy,
    profile::ExecutorConfig,
};
use futures_util::FutureExt;
use git::{GitCliError, GitRemote, GitServiceError};
use git_host::{
    CreatePrRequest, GitHostError, GitHostProvider, GitHostService, ProviderKind,
    PullRequestDetail, UnifiedPrComment, github::GhCli,
};
use serde::{Deserialize, Serialize};
use services::services::{
    config::DEFAULT_PR_DESCRIPTION_PROMPT,
    container::{ContainerService, assistant_message_in_store},
    remote_sync, vibe_pr_bases,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use ts_rs::TS;
use utils::{
    log_msg::LogMsg,
    repo_url::{normalized_repo_key, pr_in_remote},
    response::ApiResponse,
};
use uuid::Uuid;
use workspace_manager::WorkspaceManager;

use crate::{
    DeploymentImpl,
    error::ApiError,
    middleware::finish_after_disconnect,
    routes::workspaces::review_mode::{
        ReviewModeError, pick_review_remote, review_target_branch_ref,
    },
};

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct CreatePrApiRequest {
    pub title: String,
    pub body: Option<String>,
    pub target_branch: Option<String>,
    /// The PR's head (source) branch. Defaults to the workspace's work branch
    /// when omitted, preserving the original behavior. Set this to an
    /// intermediate "feature" branch (one the work branch was merged into) to
    /// open a PR from feature -> base in a three-branch workflow.
    pub head_branch: Option<String>,
    pub draft: Option<bool>,
    pub repo_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct PrBranchPlanRequest {
    pub repo_id: Uuid,
    pub after_merge: bool,
    pub base_branch: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct PrBranchPlan {
    pub head_branch: String,
    pub base_branch: Option<String>,
}

/// A read-only preview, or validation of an explicit selection, before AI work.
pub async fn pr_branch_plan(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<PrBranchPlanRequest>,
) -> Result<ResponseJson<ApiResponse<PrBranchPlan>>, ApiError> {
    let pool = &deployment.db().pool;
    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;
    let repo = Repo::find_by_id(pool, request.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;
    let git = deployment.git();
    let merges = Merge::find_by_workspace_and_repo_id(pool, workspace.id, repo.id).await?;
    let head = vibe_pr_bases::expected_head(
        git,
        &repo.path,
        &merges,
        &workspace.branch,
        &workspace_repo.target_branch,
        request.after_merge,
    )
    .map_err(ApiError::BadRequest)?;
    let base = match request.base_branch {
        Some(base) => {
            let base = base.trim().to_string();
            vibe_pr_bases::validate_base(git, &repo.path, &head, &base)
                .await
                .map_err(ApiError::BadRequest)?;
            Some(base)
        }
        None if head == workspace.branch => Some(workspace_repo.target_branch),
        None => repo.default_target_branch,
    };
    Ok(ResponseJson(ApiResponse::success(PrBranchPlan {
        head_branch: head,
        base_branch: base,
    })))
}

/// Request to generate a PR title + description by running a coding agent once,
/// read-only, in the workspace worktree that holds the branch's changes.
#[derive(Debug, Deserialize, Serialize, TS)]
pub struct GeneratePrDescriptionRequest {
    pub repo_id: Uuid,
    /// The PR's base (target) branch. Falls back to the repo's configured target
    /// branch when omitted. Used to compute the diff the agent summarizes.
    pub target_branch: Option<String>,
    /// The PR's head (source) branch. Defaults to the workspace's work branch.
    pub head_branch: Option<String>,
    /// Optional one-off agent configuration selected in the Create PR dialog.
    /// When absent, generation reuses the workspace's most recently used agent.
    pub executor_config: Option<ExecutorConfig>,
}

/// Generated PR title + description to pre-fill the Create PR dialog for review.
#[derive(Debug, Serialize, Deserialize, TS)]
pub struct GeneratePrDescriptionResponse {
    pub title: String,
    pub description: String,
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct StartPrDescriptionGenerationResponse {
    pub job_id: Uuid,
}

#[derive(Debug, Deserialize, TS)]
pub struct PrDescriptionGenerationQuery {
    pub job_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PrDescriptionGenerationStatus {
    Running,
    Completed { title: String, description: String },
    Failed { error: String },
}

struct PrDescriptionGenerationJob {
    workspace_id: Uuid,
    status: PrDescriptionGenerationStatus,
    cancel_token: CancellationToken,
    execution_process_id: Option<Uuid>,
    created_at: Instant,
}

static PR_DESCRIPTION_GENERATION_JOBS: LazyLock<
    tokio::sync::RwLock<HashMap<Uuid, PrDescriptionGenerationJob>>,
> = LazyLock::new(|| tokio::sync::RwLock::new(HashMap::new()));

const PR_GENERATE_GLOBAL_CONCURRENCY: usize = 2;

struct PrGenerationScheduler {
    active_workspaces: Arc<Mutex<HashSet<Uuid>>>,
    semaphore: Arc<Semaphore>,
}

impl PrGenerationScheduler {
    fn new(global_concurrency: usize) -> Self {
        Self {
            active_workspaces: Arc::new(Mutex::new(HashSet::new())),
            semaphore: Arc::new(Semaphore::new(global_concurrency)),
        }
    }

    fn try_acquire(
        &self,
        workspace_id: Uuid,
    ) -> Result<PrGenerationAdmission, PrGenerationAdmissionError> {
        let mut active_workspaces = self
            .active_workspaces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if active_workspaces.contains(&workspace_id) {
            return Err(PrGenerationAdmissionError::WorkspaceBusy);
        }

        let global_permit = self
            .semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| PrGenerationAdmissionError::GlobalLimitReached)?;
        active_workspaces.insert(workspace_id);

        Ok(PrGenerationAdmission {
            workspace_id,
            active_workspaces: self.active_workspaces.clone(),
            global_permit: Some(global_permit),
        })
    }
}

enum PrGenerationAdmissionError {
    WorkspaceBusy,
    GlobalLimitReached,
}

impl From<PrGenerationAdmissionError> for ApiError {
    fn from(error: PrGenerationAdmissionError) -> Self {
        match error {
            PrGenerationAdmissionError::WorkspaceBusy => ApiError::Conflict(
                "PR description generation is already running for this workspace.".to_string(),
            ),
            PrGenerationAdmissionError::GlobalLimitReached => ApiError::TooManyRequests(
                "Too many PR description generation jobs are running. Try again later.".to_string(),
            ),
        }
    }
}

struct PrGenerationAdmission {
    workspace_id: Uuid,
    active_workspaces: Arc<Mutex<HashSet<Uuid>>>,
    global_permit: Option<OwnedSemaphorePermit>,
}

impl Drop for PrGenerationAdmission {
    fn drop(&mut self) {
        let mut active_workspaces = self
            .active_workspaces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active_workspaces.remove(&self.workspace_id);
        self.global_permit.take();
    }
}

static PR_GENERATION_SCHEDULER: LazyLock<PrGenerationScheduler> =
    LazyLock::new(|| PrGenerationScheduler::new(PR_GENERATE_GLOBAL_CONCURRENCY));

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct PrDraft {
    pub repo_id: Uuid,
    pub title: String,
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Deserialize, TS)]
pub struct PrDraftQuery {
    pub repo_id: Uuid,
}

pub(super) async fn save_pr_draft(
    pool: &sqlx::SqlitePool,
    workspace_id: Uuid,
    draft: &PrDraft,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO workspace_pr_drafts (workspace_id, repo_id, title, body) VALUES (?, ?, ?, ?) \
         ON CONFLICT(workspace_id, repo_id) DO UPDATE SET title = excluded.title, \
         body = excluded.body, updated_at = datetime('now', 'subsec')",
    )
    .bind(workspace_id)
    .bind(draft.repo_id)
    .bind(&draft.title)
    .bind(&draft.body)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_pr_draft(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PrDraftQuery>,
) -> Result<ResponseJson<ApiResponse<Option<PrDraft>>>, ApiError> {
    let draft = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT repo_id, title, body FROM workspace_pr_drafts WHERE workspace_id = ? AND repo_id = ?",
    )
    .bind(workspace.id)
    .bind(query.repo_id)
    .fetch_optional(&deployment.db().pool)
    .await?
    .map(|(repo_id, title, body)| PrDraft { repo_id, title, body });
    Ok(ResponseJson(ApiResponse::success(draft)))
}

pub async fn put_pr_draft(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(draft): Json<PrDraft>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    WorkspaceRepo::find_by_workspace_and_repo_id(
        &deployment.db().pool,
        workspace.id,
        draft.repo_id,
    )
    .await?
    .ok_or(RepoError::NotFound)?;
    save_pr_draft(&deployment.db().pool, workspace.id, &draft).await?;
    Ok(ResponseJson(ApiResponse::success(())))
}

pub async fn delete_pr_draft(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PrDraftQuery>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    sqlx::query("DELETE FROM workspace_pr_drafts WHERE workspace_id = ? AND repo_id = ?")
        .bind(workspace.id)
        .bind(query.repo_id)
        .execute(&deployment.db().pool)
        .await?;
    Ok(ResponseJson(ApiResponse::success(())))
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum PrError {
    CliNotInstalled { provider: ProviderKind },
    CliNotLoggedIn { provider: ProviderKind },
    GitCliNotLoggedIn,
    GitCliNotInstalled,
    TargetBranchNotFound { branch: String },
    SameHeadAndBaseBranch { branch: String },
    UnsupportedProvider,
}

/// GitHub rejects a PR whose head and base are the same branch of the same
/// repository. Catch it up front so the caller gets an actionable error instead
/// of a generic 500 after a needless push.
fn same_head_and_base_error(
    head_branch: &str,
    head_remote: &GitRemote,
    base_branch: &str,
    base_remote: &GitRemote,
) -> Option<PrError> {
    (head_branch == base_branch
        && normalized_repo_key(&head_remote.url) == normalized_repo_key(&base_remote.url))
    .then(|| PrError::SameHeadAndBaseBranch {
        branch: head_branch.to_string(),
    })
}

#[derive(Debug, Serialize, TS)]
pub struct AttachPrResponse {
    pub pr_attached: bool,
    pub pr_url: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_status: Option<MergeStatus>,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct AttachExistingPrRequest {
    pub repo_id: Uuid,
    /// The PR's head (source) branch to search for. Defaults to the workspace's
    /// work branch when omitted. Set this to an intermediate "feature" branch to
    /// link a feature -> base PR in a three-branch workflow.
    pub head_branch: Option<String>,
    /// An explicit PR URL to resolve and attach. When absent, retains the legacy
    /// behavior of attaching the first available PR for the branch.
    pub pr_url: Option<String>,
}

#[derive(Debug, Deserialize, TS)]
pub struct ListAttachablePrsQuery {
    pub repo_id: Uuid,
    pub head_branch: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct UnlinkPrRequest {
    pub repo_id: Uuid,
    /// The specific PR to unlink (its unique URL). When omitted, every PR tracked
    /// for the workspace/repo is unlinked.
    pub pr_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct UnlinkPrResponse {
    /// Number of PR links removed from the workspace/repo.
    pub unlinked: usize,
}

#[derive(Debug, Serialize, TS)]
pub struct PrCommentsResponse {
    pub comments: Vec<UnifiedPrComment>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum GetPrCommentsError {
    NoPrAttached,
    CliNotInstalled { provider: ProviderKind },
    CliNotLoggedIn { provider: ProviderKind },
}

#[derive(Debug, Deserialize, TS)]
pub struct GetPrCommentsQuery {
    pub repo_id: Uuid,
    pub pr_number: Option<i64>,
}

#[derive(Debug, Deserialize, TS)]
pub struct SetPrReviewThreadResolvedRequest {
    pub repo_id: Uuid,
    pub pr_number: i64,
    pub thread_id: String,
    pub resolved: bool,
}

/// Whole-request budget for PR title/description generation: container reuse +
/// agent run + capture. The client timeout must strictly exceed this.
const PR_GENERATE_TIMEOUT: Duration = Duration::from_secs(300);
const PR_GENERATE_RUNNING_JOB_TTL: Duration = Duration::from_secs(360);
const PR_GENERATE_FINISHED_JOB_TTL: Duration = Duration::from_secs(10 * 60);
/// How often to poll the execution-process status while waiting for the agent.
const PR_GENERATE_POLL_INTERVAL: Duration = Duration::from_millis(750);

fn prune_pr_description_generation_jobs(jobs: &mut HashMap<Uuid, PrDescriptionGenerationJob>) {
    jobs.retain(|_, job| {
        let ttl = if matches!(job.status, PrDescriptionGenerationStatus::Running) {
            PR_GENERATE_RUNNING_JOB_TTL
        } else {
            PR_GENERATE_FINISHED_JOB_TTL
        };
        let keep = job.created_at.elapsed() < ttl;
        if !keep {
            job.cancel_token.cancel();
        }
        keep
    });
}

/// Run a coding agent ONCE, read-only, in the workspace worktree that holds the
/// branch's changes, and return a generated PR title + description for the user
/// to review in the Create PR dialog. Uses the settings prompt (or the built-in
/// default) and the workspace's own executor profile, mirroring the spec-intake
/// "Generate spec" flow.
pub async fn generate_pr_description(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    headers: HeaderMap,
    Json(request): Json<GeneratePrDescriptionRequest>,
) -> Result<ResponseJson<ApiResponse<GeneratePrDescriptionResponse>>, ApiError> {
    if headers.contains_key("x-vk-relayed") {
        return Err(ApiError::Forbidden(
            "Use the asynchronous PR generation endpoint over a remote relay connection."
                .to_string(),
        ));
    }
    let _admission = PR_GENERATION_SCHEDULER.try_acquire(workspace.id)?;
    let response = generate_pr_description_inner(
        &deployment,
        &workspace,
        request,
        CancellationToken::new(),
        None,
    )
    .await?;
    Ok(ResponseJson(ApiResponse::success(response)))
}

/// Start generation without keeping a relay request open for the full agent run.
pub async fn start_pr_description_generation(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<GeneratePrDescriptionRequest>,
) -> Result<ResponseJson<ApiResponse<StartPrDescriptionGenerationResponse>>, ApiError> {
    WorkspaceRepo::find_by_workspace_and_repo_id(
        &deployment.db().pool,
        workspace.id,
        request.repo_id,
    )
    .await?
    .ok_or(RepoError::NotFound)?;

    let mut jobs = PR_DESCRIPTION_GENERATION_JOBS.write().await;
    prune_pr_description_generation_jobs(&mut jobs);
    drop(jobs);

    let admission = PR_GENERATION_SCHEDULER.try_acquire(workspace.id)?;
    let job_id = Uuid::new_v4();
    let cancel_token = CancellationToken::new();
    let mut jobs = PR_DESCRIPTION_GENERATION_JOBS.write().await;
    jobs.insert(
        job_id,
        PrDescriptionGenerationJob {
            workspace_id: workspace.id,
            status: PrDescriptionGenerationStatus::Running,
            cancel_token: cancel_token.clone(),
            execution_process_id: None,
            created_at: Instant::now(),
        },
    );
    drop(jobs);

    tokio::spawn(async move {
        let _admission = admission;
        let generation_cancel_token = cancel_token.clone();
        let result = AssertUnwindSafe(generate_pr_description_inner(
            &deployment,
            &workspace,
            request,
            generation_cancel_token,
            Some(job_id),
        ))
        .catch_unwind()
        .await;

        let status = match result {
            Ok(Ok(result)) => PrDescriptionGenerationStatus::Completed {
                title: result.title,
                description: result.description,
            },
            Ok(Err(error)) => PrDescriptionGenerationStatus::Failed {
                error: error.to_string(),
            },
            Err(_) => {
                cleanup_tracked_pr_generation_execution(&deployment, job_id).await;
                PrDescriptionGenerationStatus::Failed {
                    error: "PR description generation stopped unexpectedly.".to_string(),
                }
            }
        };
        if cancel_token.is_cancelled() {
            PR_DESCRIPTION_GENERATION_JOBS.write().await.remove(&job_id);
            return;
        }
        if let Some(job) = PR_DESCRIPTION_GENERATION_JOBS
            .write()
            .await
            .get_mut(&job_id)
        {
            job.status = status;
        }
    });

    Ok(ResponseJson(ApiResponse::success(
        StartPrDescriptionGenerationResponse { job_id },
    )))
}

pub async fn cancel_pr_description_generation(
    Extension(workspace): Extension<Workspace>,
    Query(query): Query<PrDescriptionGenerationQuery>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let jobs = PR_DESCRIPTION_GENERATION_JOBS.read().await;
    let cancel_token = jobs
        .get(&query.job_id)
        .filter(|job| job.workspace_id == workspace.id)
        .map(|job| job.cancel_token.clone());
    drop(jobs);
    if let Some(cancel_token) = cancel_token {
        cancel_token.cancel();
    }
    Ok(ResponseJson(ApiResponse::success(())))
}

pub async fn get_pr_description_generation(
    Extension(workspace): Extension<Workspace>,
    Query(query): Query<PrDescriptionGenerationQuery>,
) -> Result<ResponseJson<ApiResponse<PrDescriptionGenerationStatus>>, ApiError> {
    let mut jobs = PR_DESCRIPTION_GENERATION_JOBS.write().await;
    prune_pr_description_generation_jobs(&mut jobs);
    let job = jobs
        .get(&query.job_id)
        .filter(|job| job.workspace_id == workspace.id)
        .ok_or_else(|| ApiError::BadRequest("PR generation job not found.".to_string()))?;

    let status = match &job.status {
        PrDescriptionGenerationStatus::Running => PrDescriptionGenerationStatus::Running,
        PrDescriptionGenerationStatus::Completed { title, description } => {
            PrDescriptionGenerationStatus::Completed {
                title: title.clone(),
                description: description.clone(),
            }
        }
        PrDescriptionGenerationStatus::Failed { error } => PrDescriptionGenerationStatus::Failed {
            error: error.clone(),
        },
    };
    Ok(ResponseJson(ApiResponse::success(status)))
}

/// How long a server-driven generation waits for a slot before giving up:
/// long enough to queue behind the drafts of other runs (two at a time, five
/// minutes each at most), which is no reason to block a run.
const PR_GENERATE_ADMISSION_WAIT: Duration = Duration::from_secs(15 * 60);
/// Name of the throwaway session a PR draft is generated in.
const PR_GENERATION_SESSION_NAME: &str = "create-pr";

/// Generate for a caller with no client to try again for it (the vibe PR
/// follow-up): while this workspace or the global limit is busy, wait for a
/// slot instead of answering "try again later". Startup reaps interrupted
/// drafts by their durable ephemeral flag, never by their user-editable name.
///
/// Nobody is there to answer this draft either. Under a policy that asks
/// (`Supervised`, `Plan`) its agent would wait on an approval until the
/// generation timed out, so it runs unattended, as every other turn the
/// server starts by itself for a vibe run does.
pub(crate) async fn generate_pr_description_when_free(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    mut request: GeneratePrDescriptionRequest,
) -> Result<GeneratePrDescriptionResponse, ApiError> {
    let executor_config =
        resolve_generation_executor_config(deployment, workspace, request.executor_config.take())
            .await?;
    request.executor_config = Some(unattended(executor_config));
    let give_up = Instant::now() + PR_GENERATE_ADMISSION_WAIT;
    let _admission = loop {
        match PR_GENERATION_SCHEDULER.try_acquire(workspace.id) {
            Ok(admission) => break admission,
            Err(busy) if Instant::now() >= give_up => return Err(busy.into()),
            Err(_) => tokio::time::sleep(Duration::from_secs(5)).await,
        }
    };
    generate_pr_description_inner(
        deployment,
        workspace,
        request,
        CancellationToken::new(),
        None,
    )
    .await
}

/// `config` for a run with nobody to answer it: tool and plan approvals are
/// skipped and the agent cannot ask questions.
fn unattended(mut config: ExecutorConfig) -> ExecutorConfig {
    config.permission_policy = Some(PermissionPolicy::DontAsk);
    config
}

async fn generate_pr_description_inner(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    request: GeneratePrDescriptionRequest,
    cancel_token: CancellationToken,
    job_id: Option<Uuid>,
) -> Result<GeneratePrDescriptionResponse, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let base_branch = request
        .target_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| workspace_repo.target_branch.clone());

    let head_branch = request
        .head_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| workspace.branch.clone());

    // Build the prompt in code. The JSON output contract and the "PR doesn't
    // exist yet" framing are ALWAYS enforced by the built-in template; a custom
    // settings prompt is folded in only as supplementary style/convention
    // context. This is deliberate: legacy custom prompts were written for the old
    // "edit the PR after it's created" flow (with `{pr_number}`/`{pr_url}` and
    // `gh pr edit` instructions), and letting one drive the whole request made
    // the agent hunt for a non-existent PR and emit prose instead of JSON.
    // A single-repo agent runs inside its repo. With several repos it runs at
    // the workspace root, where they sit side by side under their names and
    // may share the head branch: it must be told which one this PR is for.
    let shared_root_repo = if WorkspaceRepo::find_repos_for_workspace(pool, workspace.id)
        .await?
        .len()
        > 1
    {
        Repo::find_by_id(pool, request.repo_id)
            .await?
            .map(|repo| repo.name)
    } else {
        None
    };
    let prompt = {
        let config = deployment.config().read().await;
        build_pr_generation_prompt(
            &base_branch,
            &head_branch,
            shared_root_repo.as_deref(),
            config.pr_auto_description_prompt.as_deref(),
        )
    };

    let executor_config =
        resolve_generation_executor_config(deployment, workspace, request.executor_config.clone())
            .await?;

    let (title, description) = run_pr_generation(
        deployment,
        workspace,
        executor_config,
        prompt,
        &cancel_token,
        job_id,
    )
    .await?;

    if cancel_token.is_cancelled() {
        return Err(pr_generation_cancelled_error());
    }

    save_pr_draft(
        pool,
        workspace.id,
        &PrDraft {
            repo_id: request.repo_id,
            title: title.clone(),
            body: description.clone(),
        },
    )
    .await?;

    Ok(GeneratePrDescriptionResponse { title, description })
}

/// Prefer the workspace session's executor config (model / reasoning / agent
/// overrides) so generation matches the agent the user is already using. Fall
/// back to the global default profile so it still runs for a workspace with no
/// prior coding-agent process (e.g. an imported PR review workspace).
async fn resolve_generation_executor_config(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    requested_config: Option<ExecutorConfig>,
) -> Result<ExecutorConfig, ApiError> {
    if let Some(config) = requested_config {
        return Ok(config);
    }
    let pool = &deployment.db().pool;
    if let Some(session) = Session::find_latest_by_workspace_id(pool, workspace.id).await?
        && let Some(config) =
            ExecutionProcess::latest_executor_config_for_session(pool, session.id).await?
    {
        return Ok(config);
    }
    let default_profile = deployment.config().read().await.executor_profile.clone();
    Ok(default_profile.into())
}

/// Assemble the generation prompt. The built-in template (JSON contract + the
/// "PR doesn't exist yet" framing) always wins; a settings prompt is folded in
/// only as supplementary style/convention context, placed BEFORE the template so
/// the strict JSON contract stays last (and dominant), with legacy placeholders
/// and "edit the existing PR" instructions explicitly neutralized.
fn build_pr_generation_prompt(
    base_branch: &str,
    head_branch: &str,
    shared_root_repo: Option<&str>,
    custom: Option<&str>,
) -> String {
    let template = DEFAULT_PR_DESCRIPTION_PROMPT
        .replace("{base_branch}", base_branch)
        .replace("{head_branch}", head_branch);
    let template = match shared_root_repo {
        Some(repo) => format!(
            "This pull request is for the repository `{repo}` only. Its checkout is the \
             `{repo}/` directory under your working directory, next to the workspace's \
             other repositories; run the git commands below inside it (e.g. \
             `git -C {repo} log --oneline {base_branch}..HEAD`) and describe only that \
             repository's changes, even where another repository has the same branch.\n\n{template}"
        ),
        None => template,
    };

    match custom.map(str::trim).filter(|c| !c.is_empty()) {
        Some(custom) => {
            let sanitized = custom
                .replace("{pr_number}", "(the PR does not exist yet)")
                .replace("{pr_url}", "(the PR does not exist yet)");
            format!(
                "The following are project conventions for reference only. Use them for \
                 style, title format, and commit/naming conventions. IGNORE any instruction \
                 in them about updating/editing an already-created PR or running `gh pr` / \
                 `az repos pr` — the PR does not exist yet.\n\n{sanitized}\n\n---\n\n{template}"
            )
        }
        None => template,
    }
}

/// How many times to run the agent before giving up. A run that produces no
/// parseable `{title, description}` JSON is retried once (agents occasionally
/// wrap the JSON in prose or forget it); if the last attempt still fails we
/// return an error rather than shoving unstructured prose into the fields.
const PR_GENERATE_MAX_ATTEMPTS: usize = 2;

/// Run the agent (up to [`PR_GENERATE_MAX_ATTEMPTS`] times), returning the parsed
/// (title, description). Each attempt runs in the real workspace worktree and its
/// throwaway session is deleted afterward so no conversation is left behind. If
/// no attempt yields parseable JSON, an error is returned.
async fn run_pr_generation(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    executor_config: ExecutorConfig,
    prompt: String,
    cancel_token: &CancellationToken,
    job_id: Option<Uuid>,
) -> Result<(String, String), ApiError> {
    let deadline = tokio::time::Instant::now() + PR_GENERATE_TIMEOUT;

    for attempt in 1..=PR_GENERATE_MAX_ATTEMPTS {
        if cancel_token.is_cancelled() {
            return Err(pr_generation_cancelled_error());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(pr_generation_timeout_error());
        }

        // Starting an execution mutates both the DB and the child-process tracker.
        // Let that operation reach a consistent state before honoring cancellation;
        // dropping it inside select! could orphan a partially registered process.
        let ep = deployment
            .container()
            .start_oneshot_coding_agent_reusing_container(
                workspace,
                executor_config.clone(),
                prompt.clone(),
                Some(PR_GENERATION_SESSION_NAME.to_string()),
            )
            .await?;
        set_tracked_pr_generation_execution(job_id, Some(ep.id)).await;

        // Capture, then tear down the throwaway session regardless of outcome so
        // PR generation never adds a visible session/turn to the workspace.
        // Deletion cascades to the execution process + turn.
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                terminate_pr_generation_execution(deployment, ep.id).await;
                set_tracked_pr_generation_execution(job_id, None).await;
                return Err(pr_generation_cancelled_error());
            }
            _ = tokio::time::sleep_until(deadline) => {
                terminate_pr_generation_execution(deployment, ep.id).await;
                set_tracked_pr_generation_execution(job_id, None).await;
                return Err(pr_generation_timeout_error());
            }
            outcome = capture_pr_generation(deployment, &ep) => outcome,
        };
        delete_pr_generation_session(deployment, ep.session_id).await;
        set_tracked_pr_generation_execution(job_id, None).await;

        match outcome {
            Ok(Some(pr)) => return Ok(pr),
            Ok(None) => tracing::warn!(
                "PR generation attempt {attempt}/{PR_GENERATE_MAX_ATTEMPTS} produced no parseable JSON{}",
                if attempt < PR_GENERATE_MAX_ATTEMPTS {
                    "; retrying"
                } else {
                    ""
                }
            ),
            // Infra/agent failure: retry while attempts remain, else surface it.
            Err(e) if attempt < PR_GENERATE_MAX_ATTEMPTS => tracing::warn!(
                "PR generation attempt {attempt}/{PR_GENERATE_MAX_ATTEMPTS} failed: {e}; retrying"
            ),
            Err(e) => return Err(e),
        }
    }

    Err(ApiError::BadGateway(
        "The agent couldn't produce a valid PR title and description. Please try again or write them manually.".to_string(),
    ))
}

fn pr_generation_cancelled_error() -> ApiError {
    ApiError::BadRequest("PR description generation was cancelled.".to_string())
}

fn pr_generation_timeout_error() -> ApiError {
    ApiError::BadGateway(
        "PR description generation timed out. Try again or write it manually.".to_string(),
    )
}

async fn set_tracked_pr_generation_execution(
    job_id: Option<Uuid>,
    execution_process_id: Option<Uuid>,
) {
    let Some(job_id) = job_id else {
        return;
    };
    if let Some(job) = PR_DESCRIPTION_GENERATION_JOBS
        .write()
        .await
        .get_mut(&job_id)
    {
        job.execution_process_id = execution_process_id;
    }
}

async fn cleanup_tracked_pr_generation_execution(deployment: &DeploymentImpl, job_id: Uuid) {
    let execution_process_id = PR_DESCRIPTION_GENERATION_JOBS
        .read()
        .await
        .get(&job_id)
        .and_then(|job| job.execution_process_id);
    if let Some(execution_process_id) = execution_process_id {
        terminate_pr_generation_execution(deployment, execution_process_id).await;
        set_tracked_pr_generation_execution(Some(job_id), None).await;
    }
}

async fn terminate_pr_generation_execution(
    deployment: &DeploymentImpl,
    execution_process_id: Uuid,
) {
    let execution_process = match ExecutionProcess::find_by_id(
        &deployment.db().pool,
        execution_process_id,
    )
    .await
    {
        Ok(Some(execution_process)) => execution_process,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                "Failed to load PR-generation execution {execution_process_id} for termination: {error}"
            );
            return;
        }
    };

    if execution_process.status == ExecutionProcessStatus::Running
        && let Err(error) = deployment
            .container()
            .stop_execution(&execution_process, ExecutionProcessStatus::Killed)
            .await
    {
        tracing::warn!("Failed to stop PR-generation execution {execution_process_id}: {error}");
        return;
    }

    delete_pr_generation_session(deployment, execution_process.session_id).await;
}

async fn delete_pr_generation_session(deployment: &DeploymentImpl, session_id: Uuid) {
    if let Err(error) = Session::delete(&deployment.db().pool, session_id).await {
        tracing::warn!("Failed to delete throwaway PR-generation session {session_id}: {error}");
    }
}

/// Poll the one-shot agent to completion and parse its final message. Mirrors
/// the spec-intake capture loop (see `spec_intake::run_intake`). Returns
/// `Ok(None)` when the agent finished but produced nothing parseable (a
/// retryable condition); `Err` only for infra/process failures.
async fn capture_pr_generation(
    deployment: &DeploymentImpl,
    ep: &ExecutionProcess,
) -> Result<Option<(String, String)>, ApiError> {
    let pool = &deployment.db().pool;
    // Hold our own Arc to the agent's MsgStore so the exit-monitor teardown
    // (which drops the store shortly after marking the process Completed) can't
    // race our post-completion read and yield "no output".
    let mut msg_store = deployment.container().get_msg_store_by_id(&ep.id).await;
    loop {
        if msg_store.is_none() {
            msg_store = deployment.container().get_msg_store_by_id(&ep.id).await;
        }
        let current = ExecutionProcess::find_by_id(pool, ep.id)
            .await?
            .ok_or_else(|| {
                ApiError::BadGateway("PR generation process disappeared.".to_string())
            })?;
        match current.status {
            ExecutionProcessStatus::Running => tokio::time::sleep(PR_GENERATE_POLL_INTERVAL).await,
            ExecutionProcessStatus::Completed => break,
            ExecutionProcessStatus::Failed | ExecutionProcessStatus::Killed => {
                return Err(pr_generation_agent_failure(
                    msg_store.as_deref().map(|store| store.get_history()),
                ));
            }
        }
    }

    // No message, or a message with no parseable JSON → retryable (Ok(None)).
    Ok(msg_store
        .as_deref()
        .and_then(assistant_message_in_store)
        .filter(|m| !m.trim().is_empty())
        .as_deref()
        .and_then(parse_pr_description))
}

fn pr_generation_agent_failure(msgs: Option<Vec<LogMsg>>) -> ApiError {
    let detail = msgs.as_deref().and_then(|msgs| {
        msgs.iter().rev().find_map(|msg| {
            let LogMsg::JsonPatch(patch) = msg else {
                return None;
            };
            let (_, entry) = extract_normalized_entry_from_patch(patch)?;
            match entry.entry_type {
                NormalizedEntryType::RateLimitInfo(info) if info.limit_reached => Some(
                    info.resets_at.map_or_else(
                        || "The agent's usage limit was reached. Try again later.".to_string(),
                        |reset| {
                            format!(
                                "The agent's usage limit was reached. Try again after {reset}."
                            )
                        },
                    ),
                ),
                NormalizedEntryType::ErrorMessage {
                    error_type: NormalizedEntryError::SetupRequired,
                } => Some(
                    "The agent requires authentication or setup before it can generate the PR description."
                        .to_string(),
                ),
                _ => None,
            }
        })
    });

    ApiError::BadGateway(
        detail
            .unwrap_or_else(|| "The agent failed while generating the PR description.".to_string()),
    )
}

#[derive(Deserialize)]
struct PrDescriptionJson {
    title: String,
    description: String,
}

/// Parse the agent's final message into (title, description), or `None` if it
/// contains no parseable `{title, description}` JSON.
///
/// Contract: a single fenced ```json block. Fallback (for a non-empty but
/// unfenced message): the last brace-balanced JSON object anywhere in the
/// message. There is deliberately no prose fallback — an unparseable message
/// triggers a retry / error upstream rather than filling the fields with a raw
/// conversational reply.
fn parse_pr_description(message: &str) -> Option<(String, String)> {
    parse_pr_json_fence(message)
        .or_else(|| extract_last_json_object(message))
        .map(|pr| (pr.title, pr.description))
}

/// Extract and parse the last ```json fenced block in `message`.
fn parse_pr_json_fence(message: &str) -> Option<PrDescriptionJson> {
    let open = message.rfind("```json")?;
    let after = &message[open + "```json".len()..];
    let end = after.find("```")?;
    let body = after[..end].trim();
    serde_json::from_str::<PrDescriptionJson>(body).ok()
}

/// Find the last brace-balanced `{...}` object in `message` that deserializes to
/// `{title, description}`. Robust to an agent that emits the object without a
/// fence or with surrounding prose. String contents (including `{`/`}` and
/// escaped quotes) are respected while scanning.
fn extract_last_json_object(message: &str) -> Option<PrDescriptionJson> {
    let chars: Vec<char> = message.chars().collect();
    let opens: Vec<usize> = chars
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c == '{')
        .map(|(i, _)| i)
        .collect();
    for &start in opens.iter().rev() {
        let mut depth = 0i32;
        let mut in_str = false;
        let mut escaped = false;
        for (offset, &c) in chars[start..].iter().enumerate() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let candidate: String = chars[start..=start + offset].iter().collect();
                        if let Ok(pr) = serde_json::from_str::<PrDescriptionJson>(&candidate) {
                            return Some(pr);
                        }
                        break; // this object didn't parse; try an earlier '{'
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub async fn create_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<CreatePrApiRequest>,
) -> Result<ResponseJson<ApiResponse<String, PrError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let repo_path = repo.path.clone();
    let target_branch = request
        .target_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| workspace_repo.target_branch.clone());

    // The PR's head (source) branch. Defaults to the workspace's work branch,
    // but can be an intermediate "feature" branch the work branch was merged
    // into (three-branch workflow: work -> feature -> base via this PR).
    let head_branch = request
        .head_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| workspace.branch.clone());

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = PathBuf::from(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    let git = deployment.git();
    let push_remote = git.resolve_remote_for_branch(&repo_path, &head_branch)?;

    let (target_remote, base_branch) = git.pr_base_remote(&repo_path, &target_branch, &push_remote);

    if let Some(err) =
        same_head_and_base_error(&head_branch, &push_remote, &base_branch, &target_remote)
    {
        return Ok(ResponseJson(ApiResponse::error_with_data(err)));
    }

    match git.check_remote_branch_exists(&repo_path, &target_remote.url, &base_branch) {
        Ok(false) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                PrError::TargetBranchNotFound {
                    branch: target_branch.clone(),
                },
            )));
        }
        Err(GitServiceError::GitCLI(GitCliError::AuthFailed(_))) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                PrError::GitCliNotLoggedIn,
            )));
        }
        Err(GitServiceError::GitCLI(GitCliError::NotAvailable)) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                PrError::GitCliNotInstalled,
            )));
        }
        Err(e) => return Err(ApiError::GitService(e)),
        Ok(true) => {}
    }

    let no_verify = deployment.config().read().await.git_push_no_verify;
    if !git.is_worktree_clean(&worktree_path)? {
        return Err(ApiError::BadRequest(
            "Commit tracked changes before creating a pull request".to_string(),
        ));
    }
    // A new PR publishes its requested head, even when the work branch reviews another PR.
    if let Err(e) = git.push_branch_to_named_remote_if_needed(
        &worktree_path,
        &head_branch,
        &push_remote.name,
        no_verify,
    ) {
        tracing::error!("Failed to push branch to remote: {}", e);
        match e {
            GitServiceError::GitCLI(GitCliError::AuthFailed(_)) => {
                return Ok(ResponseJson(ApiResponse::error_with_data(
                    PrError::GitCliNotLoggedIn,
                )));
            }
            GitServiceError::GitCLI(GitCliError::NotAvailable) => {
                return Ok(ResponseJson(ApiResponse::error_with_data(
                    PrError::GitCliNotInstalled,
                )));
            }
            _ => return Err(ApiError::GitService(e)),
        }
    }

    let git_host = match GitHostService::from_url(&target_remote.url) {
        Ok(host) => host,
        Err(GitHostError::UnsupportedProvider) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                PrError::UnsupportedProvider,
            )));
        }
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                PrError::CliNotInstalled { provider },
            )));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    let provider = git_host.provider_kind();

    // Create the PR
    let pr_request = CreatePrRequest {
        title: request.title.clone(),
        body: request.body.clone(),
        head_branch: head_branch.clone(),
        base_branch: base_branch.clone(),
        draft: request.draft,
        head_repo_url: Some(push_remote.url.clone()),
    };

    match git_host
        .create_pr(&repo_path, &target_remote.url, &pr_request)
        .await
    {
        Ok(pr_info) => {
            super::git_events::pr_created(
                workspace.id,
                workspace_repo.repo_id,
                pr_info.number,
                &pr_info.url,
                &head_branch,
                &base_branch,
                request.draft.unwrap_or(false),
            );
            // Track the PR locally
            if let Err(e) = PullRequest::create_for_workspace(
                pool,
                workspace.id,
                workspace_repo.repo_id,
                &base_branch,
                pr_info.number,
                &pr_info.url,
                Some(&head_branch),
            )
            .await
            {
                tracing::error!("Failed to create local PR record: {}", e);
            }

            if let Ok(client) = deployment.remote_client() {
                let request = UpsertPullRequestRequest {
                    host_id: None,
                    url: pr_info.url.clone(),
                    number: pr_info.number as i32,
                    status: PullRequestStatus::Open,
                    merged_at: None,
                    merge_commit_sha: None,
                    target_branch_name: base_branch.clone(),
                    local_workspace_id: workspace.id,
                };
                tokio::spawn(async move {
                    remote_sync::sync_pr_to_remote(&client, request).await;
                });
            }

            // A successfully opened PR consumes this dialog draft. Do this on
            // the server so cleanup is reliable even if the client navigated
            // away before receiving the create response.
            if let Err(e) = sqlx::query(
                "DELETE FROM workspace_pr_drafts WHERE workspace_id = ? AND repo_id = ?",
            )
            .bind(workspace.id)
            .bind(request.repo_id)
            .execute(pool)
            .await
            {
                // The external PR already exists, so a cleanup failure must not
                // turn this successful, non-idempotent operation into an error
                // that invites the client to retry and create a duplicate PR.
                tracing::warn!(
                    workspace_id = %workspace.id,
                    repo_id = %request.repo_id,
                    error = %e,
                    "Failed to delete consumed PR draft"
                );
            }

            Ok(ResponseJson(ApiResponse::success(pr_info.url)))
        }
        Err(e) => {
            tracing::error!(
                "Failed to create PR for attempt {} using {:?}: {}",
                workspace.id,
                provider,
                e
            );
            match &e {
                GitHostError::CliNotInstalled { provider } => Ok(ResponseJson(
                    ApiResponse::error_with_data(PrError::CliNotInstalled {
                        provider: *provider,
                    }),
                )),
                GitHostError::AuthFailed(_) => Ok(ResponseJson(ApiResponse::error_with_data(
                    PrError::CliNotLoggedIn { provider },
                ))),
                // The host's rejection reason (e.g. a PR for this head already
                // exists) is what the user needs to act on.
                GitHostError::PullRequest(msg) => Ok(ResponseJson(ApiResponse::error(msg))),
                _ => Err(ApiError::GitHost(e)),
            }
        }
    }
}

async fn list_attachable_prs(
    workspace: &Workspace,
    deployment: &DeploymentImpl,
    repo_id: Uuid,
    requested_head_branch: Option<String>,
) -> Result<Result<Vec<PullRequestDetail>, PrError>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo = WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    // The PR's head (source) branch to search for. Defaults to the work branch,
    // but can be an intermediate "feature" branch in a three-branch workflow.
    let head_branch = requested_head_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| workspace.branch.clone());

    let git = deployment.git();

    // A remote-tracking head branch (e.g. "origin/feature" — used when the link
    // candidate is the repo's remote target branch) must be reduced to its bare
    // branch name. `gh pr list --head` matches GitHub's headRefName, which
    // carries no remote prefix, so "origin/feature" would never match a PR.
    let head_branch = match git.get_remote_from_branch_name(&repo.path, &head_branch) {
        Ok(remote) => head_branch
            .strip_prefix(&format!("{}/", remote.name))
            .unwrap_or(&head_branch)
            .to_string(),
        Err(_) => head_branch,
    };

    let remote = git.resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;

    let git_host = match GitHostService::from_url(&remote.url) {
        Ok(host) => host,
        Err(GitHostError::UnsupportedProvider) => {
            return Ok(Err(PrError::UnsupportedProvider));
        }
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(Err(PrError::CliNotInstalled { provider }));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    let provider = git_host.provider_kind();

    // List all PRs for branch (open, closed, and merged)
    let prs = match git_host
        .list_prs_for_branch(&repo.path, &remote.url, &head_branch)
        .await
    {
        Ok(prs) => prs,
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(Err(PrError::CliNotInstalled { provider }));
        }
        Err(GitHostError::AuthFailed(_)) => {
            return Ok(Err(PrError::CliNotLoggedIn { provider }));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    let linked_urls: HashSet<String> =
        Merge::find_by_workspace_and_repo_id(pool, workspace.id, repo_id)
            .await?
            .into_iter()
            .filter_map(|merge| match merge {
                Merge::Pr(pr) => Some(pr.pr_info.url),
                Merge::Direct(_) => None,
            })
            .collect();

    Ok(Ok(prs
        .into_iter()
        .filter(|pr| !linked_urls.contains(&pr.url))
        .collect()))
}

pub async fn list_attachable_prs_for_branch(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<ListAttachablePrsQuery>,
) -> Result<ResponseJson<ApiResponse<Vec<PullRequestDetail>, PrError>>, ApiError> {
    match list_attachable_prs(&workspace, &deployment, query.repo_id, query.head_branch).await? {
        Ok(prs) => Ok(ResponseJson(ApiResponse::success(prs))),
        Err(error) => Ok(ResponseJson(ApiResponse::error_with_data(error))),
    }
}

/// Resolve a PR's detail straight from its URL for the manual "map by link"
/// path, mapping git-host failures onto [`PrError`] the same way the branch
/// listing does. Used when branch-based matching can't find the PR the user
/// wants to link.
async fn resolve_pr_by_url(url: &str) -> Result<Result<PullRequestDetail, PrError>, ApiError> {
    let git_host = match GitHostService::from_url(url) {
        Ok(host) => host,
        Err(GitHostError::UnsupportedProvider) => return Ok(Err(PrError::UnsupportedProvider)),
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(Err(PrError::CliNotInstalled { provider }));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };
    let provider = git_host.provider_kind();
    match git_host.get_pr_status(url).await {
        Ok(pr) => Ok(Ok(pr)),
        Err(GitHostError::CliNotInstalled { provider }) => {
            Ok(Err(PrError::CliNotInstalled { provider }))
        }
        Err(GitHostError::AuthFailed(_)) => Ok(Err(PrError::CliNotLoggedIn { provider })),
        Err(e) => Err(ApiError::GitHost(e)),
    }
}

pub async fn attach_existing_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<AttachExistingPrRequest>,
) -> Result<ResponseJson<ApiResponse<AttachPrResponse, PrError>>, ApiError> {
    let pool = &deployment.db().pool;
    let pr_info = match request.pr_url.as_deref() {
        Some(url) => {
            let workspace_repo =
                WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
                    .await?
                    .ok_or(RepoError::NotFound)?;
            let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
                .await?
                .ok_or(RepoError::NotFound)?;
            let remote = deployment
                .git()
                .resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;
            match resolve_pr_by_url(url).await? {
                Ok(pr)
                    if pr_in_remote(&pr.url, &remote.url)
                        // The clone may predate a rename or transfer.
                        || canonical_remotes(std::slice::from_ref(&remote), &repo.path)
                            .await
                            .iter()
                            .any(|current| pr_in_remote(&pr.url, &current.url)) =>
                {
                    Some(pr)
                }
                Ok(_) => {
                    return Err(ApiError::BadRequest(
                        "Pull request does not belong to this repository".to_string(),
                    ));
                }
                Err(error) => return Ok(ResponseJson(ApiResponse::error_with_data(error))),
            }
        }
        None => match list_attachable_prs(
            &workspace,
            &deployment,
            request.repo_id,
            request.head_branch,
        )
        .await?
        {
            Ok(prs) => prs.into_iter().next(),
            Err(error) => return Ok(ResponseJson(ApiResponse::error_with_data(error))),
        },
    };

    if let Some(pr_info) = pr_info {
        // Save PR info locally. Use the PR's actual base/head from the host
        // rather than the workspace's target_branch — in a three-branch flow the
        // PR's base (e.g. `develop`) differs from the work branch's merge target
        // (the feature branch).
        let stored = PullRequest::create_for_workspace(
            pool,
            workspace.id,
            request.repo_id,
            &pr_info.base_branch,
            pr_info.number,
            &pr_info.url,
            Some(&pr_info.head_branch),
        )
        .await?;

        // Persist the host's status when it differs from the stored row,
        // including a closed PR that was reopened.
        if !matches!(pr_info.status, MergeStatus::Unknown) && pr_info.status != stored.pr_status {
            let merged_at = if matches!(&pr_info.status, MergeStatus::Merged) {
                pr_info.merged_at
            } else {
                None
            };
            PullRequest::update_status(
                pool,
                &pr_info.url,
                &pr_info.status,
                merged_at,
                pr_info.merge_commit_sha.clone(),
            )
            .await?;
        }

        if let Ok(client) = deployment.remote_client() {
            let pr_status = match pr_info.status {
                MergeStatus::Open => PullRequestStatus::Open,
                MergeStatus::Merged => PullRequestStatus::Merged,
                MergeStatus::Closed => PullRequestStatus::Closed,
                MergeStatus::Unknown => PullRequestStatus::Open,
            };
            let request = UpsertPullRequestRequest {
                host_id: None,
                url: pr_info.url.clone(),
                number: pr_info.number as i32,
                status: pr_status,
                merged_at: None,
                merge_commit_sha: pr_info.merge_commit_sha.clone(),
                target_branch_name: pr_info.base_branch.clone(),
                local_workspace_id: workspace.id,
            };
            tokio::spawn(async move {
                remote_sync::sync_pr_to_remote(&client, request).await;
            });
        }

        // If PR is merged, archive workspace
        if matches!(pr_info.status, MergeStatus::Merged) {
            let open_pr_count = PullRequest::count_open_for_workspace(pool, workspace.id).await?;

            if open_pr_count == 0 {
                if !workspace.pinned
                    && let Err(e) = deployment.container().archive_workspace(workspace.id).await
                {
                    tracing::error!("Failed to archive workspace {}: {}", workspace.id, e);
                }
            } else {
                tracing::info!(
                    "PR #{} was merged, leaving workspace {} active with {} open PR(s)",
                    pr_info.number,
                    workspace.id,
                    open_pr_count
                );
            }
        }

        Ok(ResponseJson(ApiResponse::success(AttachPrResponse {
            pr_attached: true,
            pr_url: Some(pr_info.url),
            pr_number: Some(pr_info.number),
            pr_status: Some(pr_info.status),
        })))
    } else {
        Ok(ResponseJson(ApiResponse::success(AttachPrResponse {
            pr_attached: false,
            pr_url: None,
            pr_number: None,
            pr_status: None,
        })))
    }
}

/// Unlink every PR tracked for a workspace/repo. This removes only the local
/// association (the row in `pull_requests`); the PR on the host is untouched.
/// Mirrors the automatic stale-PR cleanup on target-branch change, but is
/// user-triggered from the PR panel / command palette.
pub async fn unlink_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<UnlinkPrRequest>,
) -> Result<ResponseJson<ApiResponse<UnlinkPrResponse>>, ApiError> {
    let pool = &deployment.db().pool;

    // Ensure the repo actually belongs to this workspace before mutating.
    WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    // A specific `pr_url` unlinks just that PR; otherwise every PR tracked for
    // the workspace/repo is unlinked.
    let unlinked = match request.pr_url.as_deref() {
        Some(pr_url) => {
            PullRequest::delete_by_workspace_repo_and_url(
                pool,
                workspace.id,
                request.repo_id,
                pr_url,
            )
            .await?
        }
        None => {
            PullRequest::delete_by_workspace_and_repo(pool, workspace.id, request.repo_id).await?
        }
    };

    if unlinked > 0 {
        tracing::info!(
            "Unlinked {} PR(s) from workspace {} repo {} on user request",
            unlinked,
            workspace.id,
            request.repo_id
        );
    }

    Ok(ResponseJson(ApiResponse::success(UnlinkPrResponse {
        unlinked: unlinked as usize,
    })))
}

pub async fn get_pr_comments(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<GetPrCommentsQuery>,
) -> Result<ResponseJson<ApiResponse<PrCommentsResponse, GetPrCommentsError>>, ApiError> {
    let pool = &deployment.db().pool;

    // Look up the specific repo using the multi-repo pattern
    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, query.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    // Find the merge/PR for this specific repo
    let merges = Merge::find_by_workspace_and_repo_id(pool, workspace.id, query.repo_id).await?;

    // Ensure there's an attached PR for this repo
    let pr_info = match merges.into_iter().find_map(|merge| match merge {
        Merge::Pr(pr_merge)
            if query
                .pr_number
                .is_none_or(|number| number == pr_merge.pr_info.number) =>
        {
            Some(pr_merge.pr_info)
        }
        Merge::Direct(_) => None,
        Merge::Pr(_) => None,
    }) {
        Some(pr_info) => pr_info,
        _ => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                GetPrCommentsError::NoPrAttached,
            )));
        }
    };

    let git = deployment.git();
    let remote = git.resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;

    let git_host = match GitHostService::from_url(&remote.url) {
        Ok(host) => host,
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                GetPrCommentsError::CliNotInstalled { provider },
            )));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    let provider = git_host.provider_kind();

    match git_host
        .get_pr_comments(&repo.path, &remote.url, pr_info.number)
        .await
    {
        Ok(comments) => Ok(ResponseJson(ApiResponse::success(PrCommentsResponse {
            comments,
        }))),
        Err(e) => {
            tracing::error!(
                "Failed to fetch PR comments for attempt {}, PR #{}: {}",
                workspace.id,
                pr_info.number,
                e
            );
            match &e {
                GitHostError::CliNotInstalled { provider } => Ok(ResponseJson(
                    ApiResponse::error_with_data(GetPrCommentsError::CliNotInstalled {
                        provider: *provider,
                    }),
                )),
                GitHostError::AuthFailed(_) => Ok(ResponseJson(ApiResponse::error_with_data(
                    GetPrCommentsError::CliNotLoggedIn { provider },
                ))),
                _ => Err(ApiError::GitHost(e)),
            }
        }
    }
}

pub async fn set_pr_review_thread_resolved(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<SetPrReviewThreadResolvedRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let pool = &deployment.db().pool;
    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, payload.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;
    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;
    let has_pr = Merge::find_by_workspace_and_repo_id(pool, workspace.id, payload.repo_id)
        .await?
        .into_iter()
        .any(|merge| {
            matches!(
                merge,
                Merge::Pr(pr_merge) if pr_merge.pr_info.number == payload.pr_number
            )
        });
    if !has_pr {
        return Err(ApiError::GitHost(GitHostError::PullRequest(
            "Pull request is not attached to this workspace".to_string(),
        )));
    }

    let remote = deployment
        .git()
        .resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;
    GitHostService::from_url(&remote.url)?
        .set_pr_review_thread_resolved(
            &repo.path,
            &remote.url,
            payload.pr_number,
            &payload.thread_id,
            payload.resolved,
        )
        .await?;

    Ok(ResponseJson(ApiResponse::success(())))
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct CreateWorkspaceFromPrBody {
    pub repo_id: Uuid,
    pub pr_number: i64,
    pub pr_title: String,
    pub pr_url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub run_setup: bool,
    pub remote_name: Option<String>,
}

#[derive(Debug, Serialize, TS)]
pub struct CreateWorkspaceFromPrResponse {
    pub workspace: Workspace,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum CreateFromPrError {
    PrNotFound,
    BranchFetchFailed { message: String },
    CliNotInstalled { provider: ProviderKind },
    AuthFailed { message: String },
    UnsupportedProvider,
}

/// Best-effort cleanup of partially-created workspace resources.
/// Used when workspace creation from PR fails after DB records and filesystem
/// resources have already been created.
///
/// DB records are deleted synchronously (fast). Filesystem cleanup is spawned
/// as a background task to avoid blocking the error response.
async fn cleanup_failed_pr_workspace(pool: &sqlx::SqlitePool, workspace: &Workspace) {
    let workspace_id = workspace.id;

    // Gather data needed for background filesystem cleanup before deleting DB records
    let workspace_dir = workspace.container_ref.clone().map(PathBuf::from);
    let repositories = match WorkspaceRepo::find_repos_for_workspace(pool, workspace_id).await {
        Ok(repos) => repos,
        Err(e) => {
            tracing::warn!(
                "Failed to find repos for workspace {} during cleanup: {}",
                workspace_id,
                e
            );
            vec![]
        }
    };

    // Delete the workspace — FK CASCADE handles workspace_repos, sessions, merges, etc.
    if let Err(e) = Workspace::delete(pool, workspace_id).await {
        tracing::warn!(
            "Failed to delete workspace {} during cleanup: {}",
            workspace_id,
            e
        );
    }

    // Spawn background cleanup for filesystem resources (worktrees, workspace dir)
    if let Some(workspace_dir) = workspace_dir {
        tokio::spawn(async move {
            if let Err(e) = WorkspaceManager::cleanup_workspace(&workspace_dir, &repositories).await
            {
                tracing::error!(
                    "Background cleanup failed for workspace {} at {}: {}",
                    workspace_id,
                    workspace_dir.display(),
                    e
                );
                return;
            }
            let git = git::GitService::new();
            let branch = Workspace::review_branch_name(workspace_id);
            for repo in repositories {
                if git
                    .check_local_branch_exists(&repo.path, &branch)
                    .unwrap_or(false)
                    && let Err(e) = git.delete_branch(&repo.path, &branch)
                {
                    tracing::warn!("Failed to remove review branch {branch}: {e}");
                }
            }
        });
    }
}

/// `remotes` with each GitHub URL replaced by the repository's current URL
/// from `gh`: a clone made before the repository was renamed or transferred
/// keeps the old name, which GitHub still serves but a PR URL no longer
/// matches. A remote `gh` cannot resolve keeps its URL.
pub(crate) async fn canonical_remotes(remotes: &[GitRemote], repo_path: &Path) -> Vec<GitRemote> {
    futures_util::future::join_all(remotes.iter().map(|remote| async {
        let url = match GitHostService::from_url(&remote.url) {
            Ok(GitHostService::GitHub(github)) => {
                github.canonical_url(&remote.url, repo_path).await.ok()
            }
            _ => None,
        };
        GitRemote {
            name: remote.name.clone(),
            url: url.unwrap_or_else(|| remote.url.clone()),
        }
    }))
    .await
}

/// Keep the base ref as a pending marker until the private review branch is
/// checked out. The repo target and PR link retain the actual base and head.
async fn create_pr_review_rows(
    deployment: &DeploymentImpl,
    workspace_name: Option<String>,
    pr: &PrReviewInput,
) -> Result<(Workspace, Repo, GitRemote), ApiError> {
    let pool = &deployment.db().pool;

    let repo = Repo::find_by_id(pool, pr.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    // The remote that hosts the PR, checked before anything is created: a
    // review in the wrong repository would check out another PR #n or fail late.
    let remotes = deployment.git().list_remotes(&repo.path)?;
    let default = deployment.git().get_default_remote(&repo.path).ok();
    let requested = pr.remote_name.as_deref();
    let default = default.as_ref().map(|r| r.name.as_str());
    let remote = match pick_review_remote(&pr.pr_url, &remotes, requested, default) {
        // A clone made under the repository's old name still hosts the PR.
        Err(error @ ReviewModeError::PrNotInRepository { .. }) => {
            let current = canonical_remotes(&remotes, &repo.path).await;
            let found = pick_review_remote(&pr.pr_url, &current, requested, default).ok();
            if let Some(found) = found {
                tracing::warn!(
                    "Repository '{}': remote '{}' still uses the repository's old URL; it is now {}",
                    repo.name,
                    found.name,
                    found.url
                );
            }
            found
                .and_then(|found| remotes.iter().find(|r| r.name == found.name))
                .ok_or(error)
        }
        picked => picked,
    }
    .map_err(|e| ApiError::BadRequest(format!("Repository '{}': {e}", repo.name)))?
    .clone();

    let target_branch_ref = review_target_branch_ref(&remote.name, &pr.base_branch);
    deployment
        .git()
        .ensure_remote_branch(&repo.path, &remote.name, &pr.base_branch)
        .map_err(|e| {
            ApiError::BadRequest(format!(
                "Repository '{}': could not prepare review base '{target_branch_ref}' from remote '{}'; no review workspace was created: {e}",
                repo.name, remote.name
            ))
        })?;

    let workspace_id = Uuid::new_v4();
    let workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: target_branch_ref.clone(),
            name: workspace_name,
        },
        workspace_id,
    )
    .await?;

    WorkspaceRepo::create_many(
        pool,
        workspace.id,
        &[CreateWorkspaceRepo {
            repo_id: pr.repo_id,
            target_branch: target_branch_ref.clone(),
        }],
    )
    .await?;

    PullRequest::create_for_workspace(
        pool,
        workspace.id,
        pr.repo_id,
        &target_branch_ref,
        pr.pr_number,
        &pr.pr_url,
        Some(&pr.head_branch),
    )
    .await?;

    Ok((workspace, repo, remote))
}

/// Review-mode create-and-start: the review workspace checked out on the
/// request path, under the workspace's container lock. The caller marks the
/// issue "In review" and clears the prompt on success, so a failed checkout
/// stays a request error (the inner `Err` carries its message; the workspace
/// is removed again).
pub(crate) async fn setup_pr_review_workspace(
    deployment: &DeploymentImpl,
    workspace_name: Option<String>,
    pr: &PrReviewInput,
    task_id: Option<Uuid>,
) -> Result<Result<Workspace, String>, ApiError> {
    let (workspace, repo, remote) = create_pr_review_rows(deployment, workspace_name, pr).await?;
    let materialising = deployment.container().lock_container(workspace.id).await;
    let mut checked_out = checkout_pr_branch(deployment, &workspace, &repo, &remote, pr).await;
    // The issue link is how an agent's rerun finds this review: set it once the
    // checkout is usable (not while it runs), and leave no review without it.
    if checked_out.is_ok()
        && let Some(task_id) = task_id
        && let Err(error) =
            Workspace::set_task_id(&deployment.db().pool, workspace.id, Some(task_id)).await
    {
        checked_out = Err(format!("linking the review to its issue failed: {error}"));
    }
    if let Err(message) = &checked_out {
        fail_pr_checkout(deployment, &workspace, pr, message).await;
    }
    drop(materialising);
    Ok(checked_out)
}

/// Where a create-from-PR checkout running in the background stands; polled
/// by the dialog that opened the workspace, so a failure still reaches it.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
#[ts(tag = "status", rename_all = "snake_case")]
pub enum PrCheckoutStatus {
    Pending,
    Ready,
    Failed {
        message: String,
    },
    /// Not tracked (already reported long ago, or the server restarted).
    Unknown,
}

const PR_CHECKOUT_STATUS_TTL: Duration = Duration::from_secs(30 * 60);

static PR_CHECKOUTS: LazyLock<Mutex<HashMap<Uuid, (PrCheckoutStatus, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn set_pr_checkout_status(workspace_id: Uuid, status: PrCheckoutStatus) {
    let mut checkouts = PR_CHECKOUTS.lock().unwrap_or_else(|e| e.into_inner());
    checkouts.retain(|_, (_, at)| at.elapsed() < PR_CHECKOUT_STATUS_TTL);
    checkouts.insert(workspace_id, (status, Instant::now()));
}

#[derive(Debug, Deserialize)]
pub struct PrCheckoutStatusQuery {
    workspace_id: Uuid,
}

pub async fn get_pr_checkout_status(
    Query(query): Query<PrCheckoutStatusQuery>,
) -> ResponseJson<ApiResponse<PrCheckoutStatus>> {
    let status = PR_CHECKOUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&query.workspace_id)
        .map(|(status, _)| status.clone())
        .unwrap_or(PrCheckoutStatus::Unknown);
    ResponseJson(ApiResponse::success(status))
}

/// Create-from-PR: answer with the workspace before the checkout. Its rows (and
/// the setup turn, when asked for, so the page lands on it) exist first; the
/// worktree and `gh pr checkout` run in the background under the container
/// lock, taken here, so the page's own requests wait for the checkout instead
/// of racing it. The outcome is published for the dialog to poll
/// ([`get_pr_checkout_status`]); a failure fails the setup turn, removes the
/// workspace and reports the message there.
async fn start_pr_review_workspace(
    deployment: &DeploymentImpl,
    workspace_name: Option<String>,
    pr: &PrReviewInput,
    run_setup: bool,
) -> Result<Workspace, ApiError> {
    let (workspace, repo, remote) = create_pr_review_rows(deployment, workspace_name, pr).await?;

    let setup = if run_setup {
        match prepare_pr_setup(deployment, &workspace).await {
            Ok(setup) => setup,
            Err(e) => {
                fail_pr_checkout(deployment, &workspace, pr, &e.to_string()).await;
                return Err(e);
            }
        }
    } else {
        None
    };

    let materialising = deployment.container().lock_container(workspace.id).await;
    set_pr_checkout_status(workspace.id, PrCheckoutStatus::Pending);

    let deployment = deployment.clone();
    let pr = pr.clone();
    let answer = workspace.clone();
    tokio::spawn(async move {
        match checkout_pr_branch(&deployment, &workspace, &repo, &remote, &pr).await {
            Ok(checked_out) => {
                drop(materialising);
                set_pr_checkout_status(workspace.id, PrCheckoutStatus::Ready);
                tracing::info!(
                    "Checked out PR #{} into workspace {}",
                    pr.pr_number,
                    workspace.id
                );
                if let Some((session, record, action)) = setup {
                    deployment
                        .container()
                        .backfill_before_head_commit(&checked_out, &record)
                        .await;
                    if let Err(e) = deployment
                        .container()
                        .finish_execution_spawn(&checked_out, &session, &record, &action)
                        .await
                    {
                        tracing::error!("Failed to run setup script: {}", e);
                    }
                }
            }
            Err(message) => {
                if let Some((session, record, _)) = &setup {
                    deployment
                        .container()
                        .fail_execution_start(
                            session,
                            record,
                            &format!("PR checkout failed: {message}"),
                        )
                        .await;
                }
                fail_pr_checkout(&deployment, &workspace, &pr, &message).await;
                drop(materialising);
                set_pr_checkout_status(workspace.id, PrCheckoutStatus::Failed { message });
            }
        }
    });

    Ok(answer)
}

/// The setup-script turn of a review workspace, recorded before the checkout
/// (so it is the session the page opens on) and spawned after it.
async fn prepare_pr_setup(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
) -> Result<Option<(Session, ExecutionProcess, ExecutorAction)>, ApiError> {
    let pool = &deployment.db().pool;
    let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
    let Some(setup_action) = deployment.container().setup_actions_for_repos(&repos) else {
        return Ok(None);
    };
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
    .await?;
    let record = deployment
        .container()
        .create_execution_record(
            workspace,
            &session,
            &setup_action,
            &ExecutionProcessRunReason::SetupScript,
        )
        .await?;
    Ok(Some((session, record, setup_action)))
}

/// Check out the PR on a workspace-owned branch, then persist that branch as
/// the ready marker. The caller holds the workspace's container lock.
async fn checkout_pr_branch(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    repo: &Repo,
    remote: &GitRemote,
    pr: &PrReviewInput,
) -> Result<Workspace, String> {
    let container_ref = deployment
        .container()
        // Start detached at the base so gh creates the private branch and its upstream.
        .ensure_container_exists_unlocked(workspace)
        .await
        .map_err(|e| e.to_string())?;
    let worktree_path = PathBuf::from(&container_ref).join(&repo.name);
    checkout_pr_head(&deployment.db().pool, workspace, &worktree_path, remote, pr).await
}

/// Persist the ready marker only after the PR checkout has succeeded.
async fn checkout_pr_head(
    pool: &sqlx::SqlitePool,
    workspace: &Workspace,
    worktree_path: &Path,
    remote: &GitRemote,
    pr: &PrReviewInput,
) -> Result<Workspace, String> {
    let branch = Workspace::review_branch_name(workspace.id);
    // gh pr checkout handles SSH/HTTPS auth correctly regardless of fork URL.
    let repo_info = GhCli::new()
        .get_repo_info(&remote.url, worktree_path)
        .map_err(|e| format!("Failed to get repository info: {e}"))?;
    let remotes = git::GitCli::new()
        .git(worktree_path, ["remote"])
        .map_err(|e| format!("Failed to list PR checkout remotes: {e}"))?;
    GhCli::new()
        .pr_checkout(
            worktree_path,
            &repo_info.owner,
            &repo_info.repo_name,
            pr.pr_number,
            &branch,
            &remotes.lines().collect::<Vec<_>>(),
        )
        .map_err(|e| e.to_string())?;
    git::GitService::new()
        .record_review_head(worktree_path, &branch)
        .map_err(|e| format!("Failed to record PR upstream: {e}"))?;
    Workspace::update_branch_name(pool, workspace.id, &branch)
        .await
        .map_err(|e| e.to_string())?;
    Workspace::find_by_id(pool, workspace.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "workspace was deleted meanwhile".to_string())
}

#[cfg(all(test, unix))]
#[path = "pr_review_checkout_tests.rs"]
mod review_checkout_tests;

/// A checkout that failed: drop the PR link written up front (it would keep
/// pointing at the removed workspace and shadow a retry's own link) and
/// remove the workspace.
async fn fail_pr_checkout(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    pr: &PrReviewInput,
    message: &str,
) {
    let pool = &deployment.db().pool;
    tracing::error!(
        "Failed to check out PR #{} for workspace {}: {}",
        pr.pr_number,
        workspace.id,
        message
    );
    if let Err(e) = PullRequest::delete_by_workspace_and_repo(pool, workspace.id, pr.repo_id).await
    {
        tracing::warn!(
            "Failed to drop the PR link of workspace {}: {}",
            workspace.id,
            e
        );
    }
    // Re-read for the container_ref the cleanup needs to find the tree.
    let latest = Workspace::find_by_id(pool, workspace.id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| workspace.clone());
    cleanup_failed_pr_workspace(pool, &latest).await;
}

#[axum::debug_handler]
pub async fn create_workspace_from_pr(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateWorkspaceFromPrBody>,
) -> Result<ResponseJson<ApiResponse<CreateWorkspaceFromPrResponse, CreateFromPrError>>, ApiError> {
    let pr_input = PrReviewInput {
        repo_id: payload.repo_id,
        pr_number: payload.pr_number,
        pr_title: payload.pr_title.clone(),
        pr_url: payload.pr_url.clone(),
        head_branch: payload.head_branch.clone(),
        base_branch: payload.base_branch.clone(),
        remote_name: payload.remote_name.clone(),
    };

    let workspace = start_pr_review_workspace(
        &deployment,
        Some(payload.pr_title.clone()),
        &pr_input,
        payload.run_setup,
    )
    .await?;

    tracing::info!(
        "Created workspace {} from PR #{} (checkout continues in the background)",
        workspace.id,
        payload.pr_number,
    );

    Ok(ResponseJson(ApiResponse::success(
        CreateWorkspaceFromPrResponse { workspace },
    )))
}

pub fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/", post(create_pr))
        .route("/plan", post(pr_branch_plan))
        .route("/generate", post(generate_pr_description))
        .route("/generate/start", post(start_pr_description_generation))
        .route(
            "/generate/status",
            get(get_pr_description_generation).delete(cancel_pr_description_generation),
        )
        .route(
            "/draft",
            get(get_pr_draft).put(put_pr_draft).delete(delete_pr_draft),
        )
        .route("/attach", get(list_attachable_prs_for_branch))
        .route(
            "/attach",
            post(attach_existing_pr).layer(from_fn(finish_after_disconnect)),
        )
        .route("/unlink", post(unlink_pr))
        .route("/comments", get(get_pr_comments))
        .route("/comments/resolve", post(set_pr_review_thread_resolved))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, time::Instant};

    use executors::logs::{
        NormalizedEntry, NormalizedEntryType, RateLimitInfo, utils::patch::ConversationPatch,
    };
    use sqlx::SqlitePool;
    use tokio_util::sync::CancellationToken;
    use utils::log_msg::LogMsg;
    use uuid::Uuid;

    use super::{
        PR_GENERATE_FINISHED_JOB_TTL, PR_GENERATE_RUNNING_JOB_TTL, PrDescriptionGenerationJob,
        PrDescriptionGenerationStatus, PrDraft, PrGenerationAdmissionError, PrGenerationScheduler,
        build_pr_generation_prompt, parse_pr_description, pr_generation_agent_failure,
        prune_pr_description_generation_jobs, same_head_and_base_error, save_pr_draft,
    };

    #[test]
    fn same_head_and_base_branch_is_rejected_with_clear_error() {
        let remote = |url: &str| git::GitRemote {
            name: "origin".to_string(),
            url: url.to_string(),
        };
        let origin = remote("https://github.com/acme/app.git");
        let fork = remote("https://github.com/me/app.git");

        // A feature-branch head whose base fell back to the same branch.
        let err = same_head_and_base_error("2803-fix", &origin, "2803-fix", &origin)
            .expect("same branch on same repo must be rejected");
        assert_eq!(
            serde_json::to_value(err).unwrap(),
            serde_json::json!({ "type": "same_head_and_base_branch", "branch": "2803-fix" })
        );

        assert!(same_head_and_base_error("2803-fix", &origin, "dev", &origin).is_none());
        // Cross-fork PR from the fork's `main` into upstream `main` is valid.
        assert!(same_head_and_base_error("main", &fork, "main", &origin).is_none());
    }

    #[test]
    fn same_branch_url_aliases_are_rejected_without_rejecting_forks() {
        let remote = |url: &str| git::GitRemote {
            name: "example".into(),
            url: url.into(),
        };
        for (head, base) in [
            (
                "https://github.com/example/widgets.git",
                "git@github.com:example/widgets.git",
            ),
            (
                "https://github.com/example/widgets",
                "ssh://git@github.com/example/widgets.git",
            ),
            (
                "https://dev.azure.com/example/project/_git/widgets",
                "git@ssh.dev.azure.com:v3/example/project/widgets",
            ),
        ] {
            assert!(
                same_head_and_base_error(
                    "feature/example",
                    &remote(head),
                    "feature/example",
                    &remote(base)
                )
                .is_some()
            );
            assert!(
                same_head_and_base_error(
                    "feature/example",
                    &remote(head),
                    "integration",
                    &remote(base)
                )
                .is_none()
            );
        }
        for other in [
            "git@github.com:another/widgets.git",
            "git@code.example.invalid:example/widgets.git",
        ] {
            assert!(
                same_head_and_base_error(
                    "feature/example",
                    &remote("https://github.com/example/widgets.git"),
                    "feature/example",
                    &remote(other)
                )
                .is_none()
            );
        }
    }

    #[test]
    fn pr_generation_failure_reports_rate_limit_reset() {
        let reset = "2026-08-28T13:40:00Z";
        let msgs = vec![LogMsg::JsonPatch(ConversationPatch::add_normalized_entry(
            0,
            NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::RateLimitInfo(RateLimitInfo {
                    limit_reached: true,
                    resets_at: Some(reset.to_string()),
                    scope: Some("5h".to_string()),
                }),
                content: "Usage rate limit reached".to_string(),
                metadata: None,
            },
        ))];

        assert_eq!(
            pr_generation_agent_failure(Some(msgs)).to_string(),
            format!("Bad gateway: The agent's usage limit was reached. Try again after {reset}.")
        );
    }

    #[test]
    fn pr_generation_scheduler_allows_only_one_job_per_workspace() {
        let scheduler = PrGenerationScheduler::new(2);
        let workspace_id = Uuid::new_v4();

        let first = scheduler
            .try_acquire(workspace_id)
            .unwrap_or_else(|_| panic!("first admission should succeed"));
        assert!(matches!(
            scheduler.try_acquire(workspace_id),
            Err(PrGenerationAdmissionError::WorkspaceBusy)
        ));

        drop(first);
        assert!(scheduler.try_acquire(workspace_id).is_ok());
    }

    #[test]
    fn pr_generation_scheduler_rejects_instead_of_queueing_at_global_limit() {
        let scheduler = PrGenerationScheduler::new(1);
        let first = scheduler
            .try_acquire(Uuid::new_v4())
            .unwrap_or_else(|_| panic!("first admission should succeed"));

        assert!(matches!(
            scheduler.try_acquire(Uuid::new_v4()),
            Err(PrGenerationAdmissionError::GlobalLimitReached)
        ));
        assert_eq!(scheduler.semaphore.available_permits(), 0);

        drop(first);
        assert!(scheduler.try_acquire(Uuid::new_v4()).is_ok());
    }

    #[test]
    fn stale_pr_generation_jobs_are_cancelled_and_removed() {
        let stale_running_token = CancellationToken::new();
        let stale_finished_token = CancellationToken::new();
        let fresh_token = CancellationToken::new();
        let mut jobs = HashMap::from([
            (
                Uuid::new_v4(),
                PrDescriptionGenerationJob {
                    workspace_id: Uuid::new_v4(),
                    status: PrDescriptionGenerationStatus::Running,
                    cancel_token: stale_running_token.clone(),
                    execution_process_id: None,
                    created_at: Instant::now() - PR_GENERATE_RUNNING_JOB_TTL,
                },
            ),
            (
                Uuid::new_v4(),
                PrDescriptionGenerationJob {
                    workspace_id: Uuid::new_v4(),
                    status: PrDescriptionGenerationStatus::Failed {
                        error: "failed".to_string(),
                    },
                    cancel_token: stale_finished_token.clone(),
                    execution_process_id: None,
                    created_at: Instant::now() - PR_GENERATE_FINISHED_JOB_TTL,
                },
            ),
            (
                Uuid::new_v4(),
                PrDescriptionGenerationJob {
                    workspace_id: Uuid::new_v4(),
                    status: PrDescriptionGenerationStatus::Running,
                    cancel_token: fresh_token.clone(),
                    execution_process_id: None,
                    created_at: Instant::now(),
                },
            ),
        ]);

        prune_pr_description_generation_jobs(&mut jobs);

        assert_eq!(jobs.len(), 1);
        assert!(stale_running_token.is_cancelled());
        assert!(stale_finished_token.is_cancelled());
        assert!(!fresh_token.is_cancelled());
    }

    #[tokio::test]
    async fn generated_pr_draft_is_upserted_by_workspace_and_repo() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        // Mirror the migration schema (NOT NULL + defaults) so the upsert's
        // `updated_at = datetime('now', 'subsec')` path is exercised against the
        // real NOT NULL constraint rather than a permissive test-only table.
        sqlx::query(
            "CREATE TABLE workspace_pr_drafts (workspace_id BLOB NOT NULL, repo_id BLOB NOT NULL, \
             title TEXT NOT NULL, body TEXT NOT NULL, \
             created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             PRIMARY KEY (workspace_id, repo_id))",
        )
        .execute(&pool)
        .await
        .unwrap();
        let workspace_id = Uuid::new_v4();
        let repo_id = Uuid::new_v4();

        save_pr_draft(
            &pool,
            workspace_id,
            &PrDraft {
                repo_id,
                title: "First".into(),
                body: "Old body".into(),
            },
        )
        .await
        .unwrap();
        save_pr_draft(
            &pool,
            workspace_id,
            &PrDraft {
                repo_id,
                title: "Final".into(),
                body: "Generated body".into(),
            },
        )
        .await
        .unwrap();

        let stored = sqlx::query_as::<_, (String, String)>(
            "SELECT title, body FROM workspace_pr_drafts WHERE workspace_id = ? AND repo_id = ?",
        )
        .bind(workspace_id)
        .bind(repo_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored, ("Final".into(), "Generated body".into()));
    }

    #[test]
    fn parses_json_fence() {
        let msg = "Here you go:\n```json\n{\"title\": \"Add retry to sender\", \"description\": \"## Changes\\nRetries added.\"}\n```\n";
        let (title, desc) = parse_pr_description(msg).unwrap();
        assert_eq!(title, "Add retry to sender");
        assert_eq!(desc, "## Changes\nRetries added.");
    }

    #[test]
    fn parses_last_json_fence_when_multiple() {
        let msg = "```json\n{\"title\": \"first\", \"description\": \"a\"}\n```\nreconsidering...\n```json\n{\"title\": \"final\", \"description\": \"b\"}\n```";
        let (title, _) = parse_pr_description(msg).unwrap();
        assert_eq!(title, "final");
    }

    #[test]
    fn parses_bare_json_object() {
        let msg = "{\"title\": \"Bare\", \"description\": \"desc\"}";
        let (title, desc) = parse_pr_description(msg).unwrap();
        assert_eq!(title, "Bare");
        assert_eq!(desc, "desc");
    }

    #[test]
    fn extracts_unfenced_json_object_amid_prose() {
        // No fence, JSON object surrounded by prose — the field-filling must still
        // recover clean title/description rather than dumping the whole message.
        let msg = "Sure, here's the PR:\n{\"title\": \"feat(x): 개선\", \"description\": \"본문 {중괄호} 포함\"}\nLet me know!";
        let (title, desc) = parse_pr_description(msg).unwrap();
        assert_eq!(title, "feat(x): 개선");
        assert_eq!(desc, "본문 {중괄호} 포함");
    }

    #[test]
    fn picks_last_valid_json_object() {
        let msg = "{\"title\": \"first\", \"description\": \"a\"}\nthen\n{\"title\": \"second\", \"description\": \"b\"}";
        let (title, _) = parse_pr_description(msg).unwrap();
        assert_eq!(title, "second");
    }

    #[test]
    fn returns_none_when_no_parseable_json() {
        // Prose with no JSON must NOT be shoved into the fields — it yields None,
        // which triggers a retry / error upstream.
        assert!(parse_pr_description("# Fix the webhook retry\n\nSome body text.").is_none());
        assert!(parse_pr_description("브랜치 상태는 확인됐습니다. 정리하면:").is_none());
        assert!(parse_pr_description("").is_none());
    }

    #[test]
    fn prompt_substitutes_branches_without_custom() {
        let p = build_pr_generation_prompt("develop", "1821-x", None, None);
        assert!(p.contains("`1821-x`") && p.contains("`develop`"));
        assert!(!p.contains("only. Its checkout"));
        // A multi-repo workspace runs the agent above every repo: name this one.
        let p = build_pr_generation_prompt("develop", "1821-x", Some("widgets"), None);
        assert!(p.starts_with("This pull request is for the repository `widgets` only."));
        assert!(p.contains("git -C widgets log --oneline develop..HEAD"));
        assert!(p.contains("```json"));
        // No leftover legacy PR placeholders from the built-in template.
        assert!(!p.contains("{pr_number}") && !p.contains("{pr_url}"));
    }

    #[test]
    fn prompt_neutralizes_legacy_custom_and_keeps_contract_last() {
        let legacy = "Update the PR that was just created. The PR number is #{pr_number} and the URL is {pr_url}. Use gh pr edit.";
        let p = build_pr_generation_prompt("develop", "feat", Some("widgets"), Some(legacy));
        assert!(!p.contains("{pr_number}") && !p.contains("{pr_url}"));
        // The strict JSON contract from the template stays at the end.
        assert!(p.trim_end().ends_with("encode newlines as \\n."));
        // Custom text is included as reference context.
        assert!(p.contains("gh pr edit"));
    }
}
