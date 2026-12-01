import { useCallback, useMemo, useState, type ReactNode } from 'react';
import type { CreateModeInitialState } from '@/shared/types/createMode';
import { useCreateModeState } from '@/features/create-mode/model/useCreateModeState';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import {
  CreateModeContext,
  type CreateModeContextValue,
} from '@/features/create-mode/model/useCreateMode';

interface CreateModeProviderProps {
  children: ReactNode;
  initialState?: CreateModeInitialState | null;
  draftId?: string | null;
}

export function CreateModeProvider(props: CreateModeProviderProps) {
  const hostId = useHostId();
  const { profiles, configError, reloadSystem } = useUserSystem();
  const [attempt, setAttempt] = useState(0);
  const retryInitialization = useCallback(() => {
    if (!profiles || configError) void reloadSystem();
    setAttempt((n) => n + 1);
  }, [configError, profiles, reloadSystem]);

  // Each attempt owns its reads, bootstrap and debounced writes.
  return (
    <CreateModeAttempt
      key={JSON.stringify([hostId, props.draftId, attempt])}
      {...props}
      retryInitialization={retryInitialization}
    />
  );
}

function CreateModeAttempt({
  children,
  initialState,
  draftId,
  retryInitialization,
}: CreateModeProviderProps & { retryInitialization: () => void }) {
  const state = useCreateModeState({ initialState, draftId });

  const value = useMemo<CreateModeContextValue>(
    () => ({
      repos: state.repos,
      addRepo: state.addRepo,
      removeRepo: state.removeRepo,
      clearRepos: state.clearRepos,
      targetBranches: state.targetBranches,
      targetBranchModes: state.targetBranchModes,
      setTargetBranch: state.setTargetBranch,
      hasResolvedInitialRepoDefaults: state.hasResolvedInitialRepoDefaults,
      preferredExecutorConfig: state.preferredExecutorConfig,
      message: state.message,
      setMessage: state.setMessage,
      clearDraft: state.clearDraft,
      hasInitialValue: state.hasInitialValue,
      initializationError: state.initializationError,
      retryInitialization,
      linkedIssue: state.linkedIssue,
      clearLinkedIssue: state.clearLinkedIssue,
      executorConfig: state.executorConfig,
      setExecutorConfig: state.setExecutorConfig,
      attachments: state.attachments,
      setAttachments: state.setAttachments,
      workingBranch: state.workingBranch,
      setWorkingBranch: state.setWorkingBranch,
    }),
    [
      state.repos,
      state.addRepo,
      state.removeRepo,
      state.clearRepos,
      state.targetBranches,
      state.targetBranchModes,
      state.setTargetBranch,
      state.hasResolvedInitialRepoDefaults,
      state.preferredExecutorConfig,
      state.message,
      state.setMessage,
      state.clearDraft,
      state.hasInitialValue,
      state.initializationError,
      retryInitialization,
      state.linkedIssue,
      state.clearLinkedIssue,
      state.executorConfig,
      state.setExecutorConfig,
      state.attachments,
      state.setAttachments,
      state.workingBranch,
      state.setWorkingBranch,
    ]
  );

  return (
    <CreateModeContext.Provider value={value}>
      {children}
    </CreateModeContext.Provider>
  );
}
