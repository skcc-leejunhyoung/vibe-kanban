import { useMemo, type ReactNode } from 'react';
import type { CreateModeInitialState } from '@/shared/types/createMode';
import { useCreateModeState } from '@/features/create-mode/model/useCreateModeState';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { defaultWorkspaceDraftId } from '@/shared/lib/workspaceCreateState';
import { useAuth } from '@/shared/hooks/auth/useAuth';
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
  const { userId } = useAuth();
  const runtime = useAppRuntime();
  const draftId = props.draftId ?? defaultWorkspaceDraftId(runtime, hostId);
  const draftKey = JSON.stringify([userId, hostId, draftId]);
  return (
    <CreateModeAttempt
      key={draftKey}
      {...props}
      draftId={draftId}
      draftKey={draftKey}
    />
  );
}

function CreateModeAttempt({
  children,
  initialState,
  draftId,
  draftKey,
}: CreateModeProviderProps & { draftKey: string; draftId: string }) {
  const state = useCreateModeState({ initialState, draftId, draftKey });
  const { retryInitialization } = state;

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
