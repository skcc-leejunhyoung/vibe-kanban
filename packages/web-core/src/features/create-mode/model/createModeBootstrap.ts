import type {
  DraftWorkspaceData,
  DraftWorkspaceAttachment,
  ExecutorConfig,
  Repo,
} from 'shared/types';
import { ApiError, repoApi } from '@/shared/lib/api';
import type {
  CreateModeInitialState,
  LinkedIssue,
} from '@/shared/types/createMode';
import type { WorkingBranchSelection } from '@/features/create-mode/model/workingBranch';
import {
  DEFAULT_TARGET_BRANCH_MODE,
  type TargetBranchMode,
} from '@/features/create-mode/model/targetBranch';

export interface BootstrapSelectedRepo {
  repo: Repo;
  targetBranch: string | null;
  targetBranchMode: TargetBranchMode;
}

export interface CreateModeBootstrapData {
  message?: string;
  linkedIssue?: LinkedIssue | null;
  repos?: BootstrapSelectedRepo[];
  executorConfig?: ExecutorConfig | null;
  attachments?: DraftWorkspaceAttachment[];
  workingBranch?: WorkingBranchSelection;
}

export interface ResolveCreateModeBootstrapParams {
  seedState: CreateModeInitialState | null;
  scratchData?: DraftWorkspaceData;
  defaultExecutorConfig?: ExecutorConfig | null;
  isValidProfile: (config: ExecutorConfig | null) => boolean;
  hostId?: string | null;
}

export interface ResolveCreateModeBootstrapResult {
  source: 'seed' | 'scratch' | 'fresh';
  data: CreateModeBootstrapData;
}

interface PreferredRepoInput {
  repo_id: string;
  target_branch: string | null;
  create_target_branch?: boolean;
}

export async function resolveBootstrapRepos(
  preferredRepos: PreferredRepoInput[],
  hostId?: string | null
): Promise<BootstrapSelectedRepo[]> {
  const reposById = new Map<string, Repo>();

  const missingRepoIds = preferredRepos
    .map((repo) => repo.repo_id)
    .filter((repoId) => !reposById.has(repoId));

  if (missingRepoIds.length > 0) {
    const fetchedRepos = await Promise.all(
      missingRepoIds.map(async (repoId) => {
        try {
          return await repoApi.getById(repoId, hostId);
        } catch (error) {
          if (error instanceof ApiError && error.status === 404) return null;
          // A transient host failure must not remove saved repos on autosave.
          throw error;
        }
      })
    );

    for (const repo of fetchedRepos) {
      if (repo) {
        reposById.set(repo.id, repo);
      }
    }
  }

  return preferredRepos.flatMap((preferredRepo) => {
    const repo = reposById.get(preferredRepo.repo_id);
    if (!repo) return [];

    return [
      {
        repo,
        targetBranch: preferredRepo.target_branch ?? null,
        // A restored create flag means a "new"/"auto" feature branch; we can't
        // distinguish the two after the fact, so surface it as editable "new".
        targetBranchMode: preferredRepo.create_target_branch
          ? ('new' as TargetBranchMode)
          : DEFAULT_TARGET_BRANCH_MODE,
      },
    ];
  });
}

export async function resolveCreateModeBootstrap({
  seedState,
  scratchData,
  defaultExecutorConfig,
  isValidProfile,
  hostId,
}: ResolveCreateModeBootstrapParams): Promise<ResolveCreateModeBootstrapResult> {
  const hasInitialPrompt = !!seedState?.initialPrompt;
  const hasLinkedIssue = !!seedState?.linkedIssue;
  const hasPreferredRepos = (seedState?.preferredRepos?.length ?? 0) > 0;
  const hasExecutorConfig = !!seedState?.executorConfig;

  if (
    hasInitialPrompt ||
    hasLinkedIssue ||
    hasPreferredRepos ||
    hasExecutorConfig
  ) {
    const data: CreateModeBootstrapData = {};
    let appliedSeedState = false;

    if (hasInitialPrompt) {
      data.message = seedState!.initialPrompt!;
      appliedSeedState = true;
    }

    if (hasLinkedIssue) {
      data.linkedIssue = seedState!.linkedIssue!;
      appliedSeedState = true;
    }

    if (seedState?.preferredRepos && seedState.preferredRepos.length > 0) {
      const resolvedRepos = await resolveBootstrapRepos(
        seedState.preferredRepos,
        hostId
      );
      if (resolvedRepos.length > 0) {
        data.repos = resolvedRepos;
        appliedSeedState = true;
      }
    }

    if (seedState?.executorConfig && isValidProfile(seedState.executorConfig)) {
      data.executorConfig = seedState.executorConfig;
      appliedSeedState = true;
    }

    if (appliedSeedState) {
      return {
        source: 'seed',
        data,
      };
    }
  }

  if (scratchData) {
    const data: CreateModeBootstrapData = {};

    if (scratchData.message) {
      data.message = scratchData.message;
    }

    if (
      scratchData.executor_config &&
      isValidProfile(scratchData.executor_config)
    ) {
      data.executorConfig = scratchData.executor_config;
    }

    if (scratchData.linked_issue) {
      data.linkedIssue = {
        issueId: scratchData.linked_issue.issue_id,
        simpleId: scratchData.linked_issue.simple_id || undefined,
        title: scratchData.linked_issue.title || undefined,
        remoteProjectId: scratchData.linked_issue.remote_project_id,
        // GitHub link drives the "GitHub linked branch" target toggle (banner).
        githubNodeId: scratchData.linked_issue.github_node_id ?? null,
        githubRepository: scratchData.linked_issue.github_repository ?? null,
      };
    }

    if (scratchData.attachments?.length > 0) {
      data.attachments = scratchData.attachments;
    }

    // Ignore working-branch modes no longer in the union (e.g. a persisted
    // `github_linked_branch` draft from before it became a target-branch
    // toggle): those shapes carry no `name`, and the branch selector would
    // crash on `validateBranchName(undefined)`. Absent → auto.
    if (
      scratchData.working_branch &&
      ['auto', 'new', 'existing'].includes(scratchData.working_branch.mode)
    ) {
      data.workingBranch = scratchData.working_branch;
    }

    if (scratchData.repos?.length > 0) {
      const restoredRepos = await resolveBootstrapRepos(
        scratchData.repos.map((repo) => ({
          repo_id: repo.repo_id,
          target_branch: repo.target_branch ?? null,
          create_target_branch: repo.create_target_branch ?? false,
        })),
        hostId
      );

      if (restoredRepos.length > 0) {
        data.repos = restoredRepos;
      }
    }

    return {
      source: 'scratch',
      data,
    };
  }

  return {
    source: 'fresh',
    data:
      defaultExecutorConfig && isValidProfile(defaultExecutorConfig)
        ? { executorConfig: defaultExecutorConfig }
        : {},
  };
}
