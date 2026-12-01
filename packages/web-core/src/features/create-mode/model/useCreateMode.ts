import { useContext } from 'react';
import { createHmrContext } from '@/shared/lib/hmrContext';
import type {
  DraftWorkspaceAttachment,
  Repo,
  ExecutorConfig,
} from 'shared/types';
import type { WorkingBranchSelection } from '@/features/create-mode/model/workingBranch';
import type { TargetBranchMode } from '@/features/create-mode/model/targetBranch';
import type { LinkedIssue } from '@/shared/types/createMode';

export interface CreateModeContextValue {
  repos: Repo[];
  addRepo: (repo: Repo) => void;
  removeRepo: (repoId: string) => void;
  clearRepos: () => void;
  targetBranches: Record<string, string | null>;
  targetBranchModes: Record<string, TargetBranchMode>;
  setTargetBranch: (
    repoId: string,
    branch: string,
    mode?: TargetBranchMode
  ) => void;
  hasResolvedInitialRepoDefaults: boolean;
  preferredExecutorConfig: ExecutorConfig | null;
  message: string;
  setMessage: (message: string) => void;
  clearDraft: () => Promise<void>;
  /** Whether the initial value has been applied from scratch */
  hasInitialValue: boolean;
  initializationError: 'draft' | 'profiles' | 'bootstrap' | null;
  retryInitialization: () => void;
  /** Issue to link the workspace to when created */
  linkedIssue: LinkedIssue | null;
  /** Clear the linked issue */
  clearLinkedIssue: () => void;
  /** Persisted executor config (model selector state) */
  executorConfig: ExecutorConfig | null;
  /** Update executor config (triggers debounced scratch save) */
  setExecutorConfig: (config: ExecutorConfig | null) => void;
  /** Uploaded attachments persisted in the draft */
  attachments: DraftWorkspaceAttachment[];
  /** Update draft attachments (triggers debounced scratch save) */
  setAttachments: (attachments: DraftWorkspaceAttachment[]) => void;
  /** Working branch setup (auto / new name / existing branch) */
  workingBranch: WorkingBranchSelection;
  /** Update the working branch setup */
  setWorkingBranch: (workingBranch: WorkingBranchSelection) => void;
}

export const CreateModeContext =
  createHmrContext<CreateModeContextValue | null>('CreateModeContext', null);

export function useCreateMode() {
  const context = useContext(CreateModeContext);
  if (!context) {
    throw new Error('useCreateMode must be used within a CreateModeProvider');
  }
  return context;
}
