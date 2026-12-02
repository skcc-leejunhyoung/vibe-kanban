import {
  useCallback,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
} from 'react';
import type {
  DraftWorkspaceData,
  DraftWorkspaceAttachment,
  ExecutorConfig,
  Repo,
} from 'shared/types';
import { ScratchType } from 'shared/types';
import {
  PROJECT_ISSUES_SHAPE,
  type Workspace as RemoteWorkspace,
} from 'shared/remote-types';
import { useWorkspaces } from '@/shared/hooks/useWorkspaces';
import { useUserContext } from '@/shared/hooks/useUserContext';
import type { CreateModeContextValue } from './useCreateMode';
import { useScratch } from '@/shared/hooks/useScratch';
import { useDebouncedCallback } from '@/shared/hooks/useDebouncedCallback';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import { useShape } from '@/shared/integrations/electric/hooks';
import { repoApi } from '@/shared/lib/api';
import { resolveCreateModeBootstrap } from '@/features/create-mode/model/createModeBootstrap';
import { useWorkspaceCreateDefaults } from '@/shared/hooks/useWorkspaceCreateDefaults';
import { getValidProjectRepoDefaults } from '@/shared/hooks/useProjectRepoDefaults';
import { useHostId } from '@/shared/providers/HostIdProvider';
import {
  pendingDraftWrite,
  unsavedDraft,
  workspaceDraftSignal,
  writeWorkspaceDraft,
} from '@/shared/lib/workspaceDraftWrites';
import type {
  CreateModeInitialState,
  LinkedIssue,
} from '@/shared/types/createMode';
import {
  AUTO_WORKING_BRANCH,
  type WorkingBranchSelection,
} from '@/features/create-mode/model/workingBranch';
import {
  DEFAULT_TARGET_BRANCH_MODE,
  targetBranchModeCreates,
  type TargetBranchMode,
} from '@/features/create-mode/model/targetBranch';

// ============================================================================
// Types
// ============================================================================

/** Unified repo model - keeps repo and branch together */
interface SelectedRepo {
  repo: Repo;
  targetBranch: string | null;
  /** How the target ("feature") branch is set up (existing / new / auto). */
  targetBranchMode: TargetBranchMode;
}

type Phase = 'loading' | 'ready' | 'error';

interface DraftState {
  phase: Phase;
  error: string | null;
  repos: SelectedRepo[];
  message: string;
  linkedIssue: LinkedIssue | null;
  executorConfig: ExecutorConfig | null;
  attachments: DraftWorkspaceAttachment[];
  workingBranch: WorkingBranchSelection;
}

type DraftAction =
  | {
      type: 'INIT_COMPLETE';
      data: Partial<Omit<DraftState, 'phase' | 'error'>>;
    }
  | { type: 'INIT_ERROR'; error: string }
  | { type: 'RETRY' }
  | { type: 'SET_PROJECT'; projectId: string | null }
  | {
      type: 'ADD_REPO';
      repo: Repo;
      targetBranch: string | null;
      targetBranchMode: TargetBranchMode;
    }
  | { type: 'SET_REPOS_IF_EMPTY'; repos: SelectedRepo[] }
  | { type: 'REMOVE_REPO'; repoId: string }
  | {
      type: 'SET_TARGET_BRANCH';
      repoId: string;
      branch: string;
      mode: TargetBranchMode;
    }
  | { type: 'SET_MESSAGE'; message: string }
  | { type: 'CLEAR_REPOS' }
  | { type: 'CLEAR' }
  | { type: 'CLEAR_LINKED_ISSUE' }
  | { type: 'RESOLVE_LINKED_ISSUE'; simpleId: string; title: string }
  | {
      type: 'SET_EXECUTOR_CONFIG';
      config: ExecutorConfig | null;
    }
  | { type: 'SET_ATTACHMENTS'; attachments: DraftWorkspaceAttachment[] }
  | { type: 'SET_WORKING_BRANCH'; workingBranch: WorkingBranchSelection };

// ============================================================================
// Reducer
// ============================================================================

const draftInitialState: DraftState = {
  phase: 'loading',
  error: null,
  repos: [],
  message: '',
  linkedIssue: null,
  executorConfig: null,
  attachments: [],
  workingBranch: AUTO_WORKING_BRANCH,
};

const clearedDraftState: DraftState = { ...draftInitialState, phase: 'ready' };

function draftReducer(state: DraftState, action: DraftAction): DraftState {
  switch (action.type) {
    case 'INIT_COMPLETE':
      return {
        ...state,
        phase: 'ready',
        error: null,
        ...action.data,
      };

    case 'RETRY':
      return draftInitialState;

    case 'INIT_ERROR':
      return {
        ...state,
        phase: 'error',
        error: action.error,
      };

    case 'ADD_REPO': {
      // Don't add duplicate repos
      if (state.repos.some((r) => r.repo.id === action.repo.id)) {
        return state;
      }
      return {
        ...state,
        repos: [
          ...state.repos,
          {
            repo: action.repo,
            targetBranch: action.targetBranch,
            targetBranchMode: action.targetBranchMode,
          },
        ],
      };
    }

    case 'SET_REPOS_IF_EMPTY':
      if (state.repos.length > 0) {
        return state;
      }
      return { ...state, repos: action.repos };

    case 'REMOVE_REPO':
      return {
        ...state,
        repos: state.repos.filter((r) => r.repo.id !== action.repoId),
      };

    case 'SET_TARGET_BRANCH':
      return {
        ...state,
        repos: state.repos.map((r) =>
          r.repo.id === action.repoId
            ? {
                ...r,
                targetBranch: action.branch,
                targetBranchMode: action.mode,
              }
            : r
        ),
      };

    case 'SET_MESSAGE':
      return { ...state, message: action.message };

    case 'CLEAR_REPOS':
      return { ...state, repos: [] };

    case 'CLEAR':
      return clearedDraftState;

    case 'CLEAR_LINKED_ISSUE':
      return { ...state, linkedIssue: null };

    case 'RESOLVE_LINKED_ISSUE':
      if (!state.linkedIssue) return state;
      return {
        ...state,
        linkedIssue: {
          ...state.linkedIssue,
          simpleId: action.simpleId,
          title: action.title,
        },
      };

    case 'SET_EXECUTOR_CONFIG':
      return { ...state, executorConfig: action.config };

    case 'SET_ATTACHMENTS':
      return { ...state, attachments: action.attachments };

    case 'SET_WORKING_BRANCH':
      return { ...state, workingBranch: action.workingBranch };

    default:
      return state;
  }
}

// ============================================================================
// Constants
// ============================================================================

function getLatestWorkspaceIdForRemoteProject({
  remoteWorkspaces,
  localWorkspaceIds,
  remoteProjectId,
}: {
  remoteWorkspaces: RemoteWorkspace[];
  localWorkspaceIds: Set<string>;
  remoteProjectId: string;
}): string | null {
  let latestWorkspaceId: string | null = null;
  let latestUpdatedAt = Number.NEGATIVE_INFINITY;

  for (const workspace of remoteWorkspaces) {
    if (!workspace.issue_id) continue;
    if (workspace.project_id !== remoteProjectId) continue;
    if (!workspace.local_workspace_id) continue;
    if (!localWorkspaceIds.has(workspace.local_workspace_id)) continue;

    const updatedAt = new Date(workspace.updated_at).getTime();
    if (updatedAt > latestUpdatedAt) {
      latestUpdatedAt = updatedAt;
      latestWorkspaceId = workspace.local_workspace_id;
    }
  }

  return latestWorkspaceId;
}

// ============================================================================
// Hook
// ============================================================================

interface UseCreateModeStateParams {
  draftKey: string;
  initialState?: CreateModeInitialState | null;
  draftId: string;
}

interface UseCreateModeStateResult {
  retryInitialization: () => void;
  repos: Repo[];
  targetBranches: Record<string, string | null>;
  targetBranchModes: Record<string, TargetBranchMode>;
  hasResolvedInitialRepoDefaults: boolean;
  preferredExecutorConfig: ExecutorConfig | null;
  message: string;
  initializationError: CreateModeContextValue['initializationError'];
  hasInitialValue: boolean;
  linkedIssue: LinkedIssue | null;
  executorConfig: ExecutorConfig | null;
  setMessage: (message: string) => void;
  addRepo: (repo: Repo) => void;
  removeRepo: (repoId: string) => void;
  clearRepos: () => void;
  setTargetBranch: (
    repoId: string,
    branch: string,
    mode?: TargetBranchMode
  ) => void;
  clearDraft: () => Promise<void>;
  clearLinkedIssue: () => void;
  setExecutorConfig: (config: ExecutorConfig | null) => void;
  attachments: DraftWorkspaceAttachment[];
  setAttachments: (attachments: DraftWorkspaceAttachment[]) => void;
  workingBranch: WorkingBranchSelection;
  setWorkingBranch: (workingBranch: WorkingBranchSelection) => void;
}

export function useCreateModeState({
  initialState,
  draftId,
  draftKey,
}: UseCreateModeStateParams): UseCreateModeStateResult {
  const {
    profiles,
    config,
    configError,
    configRefreshing,
    reloadSystem,
    loading: systemLoading,
  } = useUserSystem();
  const hostId = useHostId();

  const draftSignal = useRef<AbortSignal | null>(null);
  const [canRead, setCanRead] = useState(false);
  useEffect(() => {
    draftSignal.current = workspaceDraftSignal();
    let active = true;
    const enable = () => {
      if (active) setCanRead(true);
    };
    const pending = pendingDraftWrite(draftKey);
    if (pending) void pending.then(enable, enable);
    else enable();
    return () => {
      active = false;
    };
  }, [draftKey]);

  const {
    scratch,
    updateScratch,
    deleteScratch,
    isLoading: scratchLoading,
    error: scratchError,
    retry: retryScratch,
  } = useScratch(ScratchType.DRAFT_WORKSPACE, draftId, { enabled: canRead });

  const [state, dispatch] = useReducer(draftReducer, draftInitialState);

  // Capture initial seed state once on mount.
  const seedStateRef = useRef<CreateModeInitialState | null>(
    initialState ?? null
  );
  const initialization = useRef<symbol | null>(null);
  const retryInitialization = useCallback(() => {
    if (state.phase === 'ready') return;
    initialization.current = null;
    retryScratch();
    if (!profiles || configError) void reloadSystem();
    dispatch({ type: 'RETRY' });
  }, [state.phase, retryScratch, profiles, configError, reloadSystem]);

  // Profile validator
  const isValidProfile = useCallback(
    (config: ExecutorConfig | null): boolean => {
      if (!config || !profiles) return false;
      const { executor, variant } = config;
      if (!(executor in profiles)) return false;
      if (variant === null || variant === undefined) return true;
      return variant in profiles[executor];
    },
    [profiles]
  );

  // ============================================================================
  // Single initialization effect
  // ============================================================================
  useEffect(() => {
    if (!canRead || initialization.current) return;
    if (scratchLoading || scratchError || configError) return;
    if (systemLoading) return;
    if (!profiles) return;

    const attempt = Symbol();
    initialization.current = attempt;
    const seedState = seedStateRef.current;
    const scratchData: DraftWorkspaceData | undefined =
      scratch?.payload?.type === 'DRAFT_WORKSPACE'
        ? scratch.payload.data
        : undefined;

    const unsaved = unsavedDraft(draftKey);
    void resolveCreateModeBootstrap({
      seedState: unsaved ? null : seedState,
      scratchData: unsaved ?? scratchData,
      defaultExecutorConfig: config?.executor_profile
        ? {
            executor: config.executor_profile.executor,
            variant: config.executor_profile.variant,
          }
        : null,
      isValidProfile,
      hostId,
    })
      .then(({ data }) => {
        if (initialization.current === attempt)
          dispatch({ type: 'INIT_COMPLETE', data });
      })
      .catch((e) => {
        if (initialization.current !== attempt) return;
        console.error('[useCreateModeState] Initialization failed:', e);
        dispatch({
          type: 'INIT_ERROR',
          error: e instanceof Error ? e.message : 'Failed to initialize',
        });
      });
  }, [
    canRead,
    state.phase,
    draftKey,
    scratchLoading,
    scratchError,
    configError,
    systemLoading,
    profiles,
    config?.executor_profile,
    scratch,
    isValidProfile,
    hostId,
  ]);

  // ============================================================================
  // Auto-select project when none selected
  // ============================================================================
  const hasAttemptedAutoSelect = useRef(false);
  const repoDefaultsSourceRef = useRef<string | null>(null);
  const hasAppliedRepoDefaultsRef = useRef(false);
  const [projectDefaultsStatus, setProjectDefaultsStatus] = useState<
    'pending' | 'applied' | 'empty' | 'n/a'
  >('pending');
  // Fetch most recent workspace to seed project selection only
  const {
    workspaces: activeWorkspaces,
    archivedWorkspaces,
    isLoading,
    isArchivedLoading,
  } = useWorkspaces(state.phase === 'ready');
  // Defaults latch once resolved, and the issue's latest workspace is often
  // archived, so wait for the archive too.
  const localWorkspacesLoading = isLoading || isArchivedLoading;
  const { workspaces: remoteWorkspaces, isLoading: remoteWorkspacesLoading } =
    useUserContext();
  const mostRecentWorkspace = activeWorkspaces[0] ?? archivedWorkspaces[0];
  const localWorkspaceIds = useMemo(
    () =>
      new Set([
        ...activeWorkspaces.map((workspace) => workspace.id),
        ...archivedWorkspaces.map((workspace) => workspace.id),
      ]),
    [activeWorkspaces, archivedWorkspaces]
  );

  const lastWorkspaceId = mostRecentWorkspace?.id ?? null;
  const sourceWorkspaceId = useMemo(() => {
    if (state.linkedIssue) {
      const linkedIssueWorkspaceId = getLatestWorkspaceIdForRemoteProject({
        remoteWorkspaces,
        localWorkspaceIds,
        remoteProjectId: state.linkedIssue.remoteProjectId,
      });
      return linkedIssueWorkspaceId ?? lastWorkspaceId;
    }
    return lastWorkspaceId;
  }, [state.linkedIssue, remoteWorkspaces, localWorkspaceIds, lastWorkspaceId]);

  const shouldLoadWorkspaceDefaults =
    state.phase === 'ready' &&
    !localWorkspacesLoading &&
    (!state.linkedIssue || !remoteWorkspacesLoading);

  const { preferredRepos, preferredExecutorConfig, hasResolvedPreferredRepos } =
    useWorkspaceCreateDefaults({
      sourceWorkspaceId,
      enabled: shouldLoadWorkspaceDefaults,
    });

  const hasResolvedInitialRepoDefaults =
    (state.phase === 'ready' &&
      !localWorkspacesLoading &&
      (!state.linkedIssue || !remoteWorkspacesLoading) &&
      hasResolvedPreferredRepos &&
      (preferredRepos.length === 0 ||
        state.repos.length > 0 ||
        hasAppliedRepoDefaultsRef.current)) ||
    state.repos.length > 0;

  useEffect(() => {
    if (state.phase !== 'ready') return;
    if (hasAttemptedAutoSelect.current) return;

    hasAttemptedAutoSelect.current = true;
  }, [state.phase]);

  // When no linked issue with a project, mark project defaults as not applicable
  useEffect(() => {
    if (state.phase !== 'ready') return;
    if (!state.linkedIssue?.remoteProjectId) {
      setProjectDefaultsStatus('n/a');
    }
  }, [state.phase, state.linkedIssue?.remoteProjectId]);

  // ============================================================================
  // Auto-apply repos/branches defaults for fresh drafts
  // ============================================================================
  useEffect(() => {
    if (repoDefaultsSourceRef.current === sourceWorkspaceId) return;
    repoDefaultsSourceRef.current = sourceWorkspaceId;
    hasAppliedRepoDefaultsRef.current = false;
  }, [sourceWorkspaceId]);

  // When project defaults resolve as empty, allow Effect A to fire as fallback
  useEffect(() => {
    if (projectDefaultsStatus === 'empty') {
      hasAppliedRepoDefaultsRef.current = false;
    }
  }, [projectDefaultsStatus]);

  useEffect(() => {
    if (!shouldLoadWorkspaceDefaults) return;
    if (!hasResolvedPreferredRepos) return;
    // When a project is linked, wait for project defaults to resolve first
    if (
      state.linkedIssue?.remoteProjectId &&
      projectDefaultsStatus === 'pending'
    )
      return;
    if (hasAppliedRepoDefaultsRef.current) return;

    hasAppliedRepoDefaultsRef.current = true;
    if (state.repos.length > 0) return;
    if (preferredRepos.length === 0) return;

    dispatch({
      type: 'SET_REPOS_IF_EMPTY',
      repos: preferredRepos.map((repo) => ({
        repo,
        targetBranch: repo.target_branch || null,
        targetBranchMode: DEFAULT_TARGET_BRANCH_MODE,
      })),
    });
  }, [
    shouldLoadWorkspaceDefaults,
    hasResolvedPreferredRepos,
    state.repos.length,
    preferredRepos,
    projectDefaultsStatus,
    state.linkedIssue?.remoteProjectId,
  ]);

  // ============================================================================
  // Scratch project-repo defaults (async, non-blocking)
  // ============================================================================
  const scratchDefaultsProjectRef = useRef<string | null>(null);

  useEffect(() => {
    const remoteProjectId = state.linkedIssue?.remoteProjectId;
    if (!remoteProjectId) return;
    if (state.repos.length > 0) return;
    const lookupKey = `${hostId ?? 'local'}:${remoteProjectId}`;
    if (scratchDefaultsProjectRef.current === lookupKey) return;

    scratchDefaultsProjectRef.current = lookupKey;
    let cancelled = false;

    (async () => {
      try {
        const allRepos = await repoApi.list(hostId);
        if (cancelled) return;

        const availableRepoIds = new Set(allRepos.map((r) => r.id));
        // The same host the repo list above came from.
        const scratchDefaults = await getValidProjectRepoDefaults(
          remoteProjectId,
          availableRepoIds,
          hostId
        );
        if (cancelled) return;

        if (scratchDefaults.length === 0) {
          setProjectDefaultsStatus('empty');
          return;
        }

        const reposById = new Map(allRepos.map((r) => [r.id, r]));
        const selectedRepos = scratchDefaults.flatMap((d) => {
          const repo = reposById.get(d.repo_id);
          if (!repo) return [];
          return [
            {
              repo,
              targetBranch: d.target_branch || null,
              targetBranchMode: DEFAULT_TARGET_BRANCH_MODE,
            },
          ];
        });

        if (selectedRepos.length > 0) {
          dispatch({ type: 'SET_REPOS_IF_EMPTY', repos: selectedRepos });
          setProjectDefaultsStatus('applied');
        } else {
          setProjectDefaultsStatus('empty');
        }
      } catch (err) {
        console.warn(
          '[useCreateModeState] Scratch defaults lookup failed:',
          err
        );
        setProjectDefaultsStatus('empty');
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [hostId, state.linkedIssue?.remoteProjectId, state.repos.length]);

  // ============================================================================
  // Persistence to scratch (debounced)
  // ============================================================================
  const clearing = useRef(false);
  const hasWritten = useRef(false);
  const { debounced: debouncedSave, flush: flushSave } = useDebouncedCallback(
    async (data: DraftWorkspaceData) => {
      const isEmpty =
        !data.message.trim() &&
        data.repos.length === 0 &&
        !data.executor_config &&
        !data.linked_issue &&
        (!data.working_branch || data.working_branch.mode === 'auto') &&
        data.attachments.length === 0;

      if (
        clearing.current ||
        (isEmpty && !scratch && !hasWritten.current && !unsavedDraft(draftKey))
      )
        return;
      hasWritten.current = true;

      try {
        const signal = draftSignal.current;
        if (!signal || signal.aborted) return;
        await writeWorkspaceDraft(draftKey, data, signal, () =>
          updateScratch({ payload: { type: 'DRAFT_WORKSPACE', data } }, signal)
        );
      } catch (e) {
        console.error('[useCreateModeState] Failed to save:', e);
      }
    },
    500
  );

  useEffect(() => {
    window.addEventListener('pagehide', flushSave);
    return () => {
      window.removeEventListener('pagehide', flushSave);
      flushSave();
    };
  }, [flushSave]);

  useEffect(() => {
    if (
      state.phase !== 'ready' ||
      state === clearedDraftState ||
      clearing.current
    )
      return;

    debouncedSave({
      message: state.message,
      repos: state.repos.map((r) => ({
        repo_id: r.repo.id,
        target_branch: r.targetBranch ?? '',
        create_target_branch: targetBranchModeCreates(r.targetBranchMode),
      })),
      executor_config: state.executorConfig ?? null,
      linked_issue: state.linkedIssue
        ? {
            issue_id: state.linkedIssue.issueId,
            simple_id: state.linkedIssue.simpleId ?? '',
            title: state.linkedIssue.title ?? '',
            remote_project_id: state.linkedIssue.remoteProjectId,
            // Keep the GitHub link on the linked-issue row so the linked-branch
            // toggle can be restored regardless of the current working-branch mode.
            github_node_id: state.linkedIssue.githubNodeId ?? null,
            github_repository: state.linkedIssue.githubRepository ?? null,
          }
        : null,
      attachments: state.attachments,
      working_branch: state.workingBranch,
    });
  }, [state, debouncedSave]);

  // ============================================================================
  // Resolve linked issue details from Electric (when simpleId/title are missing)
  // ============================================================================
  const needsIssueResolution =
    !!state.linkedIssue && !state.linkedIssue.simpleId;
  const issueProjectId = state.linkedIssue?.remoteProjectId ?? '';

  const { data: issuesForResolution } = useShape(
    PROJECT_ISSUES_SHAPE,
    { project_id: issueProjectId },
    { enabled: needsIssueResolution && !!issueProjectId }
  );

  useEffect(() => {
    if (!needsIssueResolution || !state.linkedIssue) return;
    const issue = issuesForResolution.find(
      (i) => i.id === state.linkedIssue!.issueId
    );
    if (issue) {
      dispatch({
        type: 'RESOLVE_LINKED_ISSUE',
        simpleId: issue.simple_id,
        title: issue.title,
      });
    }
  }, [needsIssueResolution, issuesForResolution, state.linkedIssue]);

  // ============================================================================
  // Derived state
  // ============================================================================
  const repos = useMemo(() => state.repos.map((r) => r.repo), [state.repos]);

  const targetBranches = useMemo(
    () =>
      state.repos.reduce(
        (acc, r) => {
          acc[r.repo.id] = r.targetBranch;
          return acc;
        },
        {} as Record<string, string | null>
      ),
    [state.repos]
  );

  const targetBranchModes = useMemo(
    () =>
      state.repos.reduce(
        (acc, r) => {
          acc[r.repo.id] = r.targetBranchMode;
          return acc;
        },
        {} as Record<string, TargetBranchMode>
      ),
    [state.repos]
  );

  // ============================================================================
  // Actions
  // ============================================================================
  const setMessage = useCallback((message: string) => {
    dispatch({ type: 'SET_MESSAGE', message });
  }, []);

  const addRepo = useCallback((repo: Repo) => {
    // Branch is always selected manually by the user.
    dispatch({
      type: 'ADD_REPO',
      repo,
      targetBranch: null,
      targetBranchMode: DEFAULT_TARGET_BRANCH_MODE,
    });
  }, []);

  const removeRepo = useCallback((repoId: string) => {
    dispatch({ type: 'REMOVE_REPO', repoId });
  }, []);

  const clearRepos = useCallback(() => {
    dispatch({ type: 'CLEAR_REPOS' });
  }, []);

  const setTargetBranch = useCallback(
    (
      repoId: string,
      branch: string,
      mode: TargetBranchMode = DEFAULT_TARGET_BRANCH_MODE
    ) => {
      dispatch({ type: 'SET_TARGET_BRANCH', repoId, branch, mode });
    },
    []
  );

  const clearDraft = useCallback(async () => {
    try {
      flushSave();
      clearing.current = true;
      const signal = draftSignal.current;
      if (!signal || signal.aborted) return;
      await writeWorkspaceDraft(draftKey, null, signal, () =>
        deleteScratch(signal)
      );
      hasWritten.current = false;
      dispatch({ type: 'CLEAR' });
    } catch (e) {
      console.error('[useCreateModeState] Failed to clear:', e);
    } finally {
      clearing.current = false;
    }
  }, [flushSave, draftKey, deleteScratch]);

  const clearLinkedIssue = useCallback(() => {
    dispatch({ type: 'CLEAR_LINKED_ISSUE' });
  }, []);

  const setExecutorConfig = useCallback((config: ExecutorConfig | null) => {
    dispatch({ type: 'SET_EXECUTOR_CONFIG', config });
  }, []);

  const setAttachments = useCallback(
    (attachments: DraftWorkspaceAttachment[]) => {
      dispatch({ type: 'SET_ATTACHMENTS', attachments });
    },
    []
  );

  const setWorkingBranch = useCallback(
    (workingBranch: WorkingBranchSelection) => {
      dispatch({ type: 'SET_WORKING_BRANCH', workingBranch });
    },
    []
  );

  return {
    repos,
    targetBranches,
    targetBranchModes,
    hasResolvedInitialRepoDefaults,
    preferredExecutorConfig,
    message: state.message,
    retryInitialization,
    initializationError:
      state.phase === 'ready'
        ? null
        : scratchError
          ? 'draft'
          : !systemLoading && !configRefreshing && (configError || !profiles)
            ? 'profiles'
            : state.phase === 'error'
              ? 'bootstrap'
              : null,
    hasInitialValue: state.phase === 'ready',
    linkedIssue: state.linkedIssue,
    executorConfig: state.executorConfig,
    setMessage,
    addRepo,
    removeRepo,
    clearRepos,
    setTargetBranch,
    clearDraft,
    clearLinkedIssue,
    setExecutorConfig,
    attachments: state.attachments,
    setAttachments,
    workingBranch: state.workingBranch,
    setWorkingBranch,
  };
}
