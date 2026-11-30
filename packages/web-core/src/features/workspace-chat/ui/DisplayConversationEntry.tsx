import {
  useMemo,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from 'react';
import { useQuery } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import type { TFunction } from 'i18next';
import {
  ActionType,
  BaseAgentCapability,
  ExecutionProcessStatus,
  NormalizedEntry,
  ToolStatus,
  ToolResult,
  TodoItem,
  type RepoWithTargetBranch,
  type SubagentControl,
  type SubagentControlTarget,
  type ArtifactReference,
} from 'shared/types';
import type { WorkspaceWithSession } from '@/shared/types/attempt';
import { parseDiffStats } from '@/shared/lib/diffStatsParser';
import {
  usePersistedExpanded,
  type PersistKey,
} from '@/shared/stores/useUiPreferencesStore';
import { getActualTheme } from '@/shared/lib/theme';
import { getFileIcon } from '@/shared/lib/fileTypeIcon';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import { useTheme } from '@/shared/hooks/useTheme';
import WYSIWYGEditor from '@/shared/components/WYSIWYGEditor';
import {
  artifactsApi,
  attachmentsApi,
  executionProcessesApi,
} from '@/shared/lib/api';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { ExecutionProcessesContext } from '@/shared/hooks/useExecutionProcessesContext';
import { isPendingProcessId } from '@/shared/providers/executionProcessScope';
import { ImagePreviewDialog } from '@/shared/dialogs/wysiwyg/ImagePreviewDialog';
import { ArtifactCards, useExecutionArtifacts } from './ArtifactCards';
import { DrawerArtifact } from './DrawerArtifact';
import { drawerArtifactId } from '@/shared/lib/drawer';
import {
  type ArtifactSegment,
  findSegmentArtifact,
  segmentRejection,
  splitArtifactSegments,
  subagentScope,
} from './artifact-preview';
import { statusFirstSentence } from '@/shared/lib/statusNote';
import { StatusNoteChip } from '@vibe/ui/components/WorkspaceStatusStrip';
import { formatClock } from '@/shared/lib/date';
import { useMessageEditContext } from '../model/contexts/MessageEditContext';
import { useWritingStatusKey } from '../model/hooks/useLiveStatus';
import type { UseResetProcessResult } from '../model/hooks/useResetProcess';
import { useChangesViewActions } from '@/shared/hooks/useChangesView';
import { useLogsPanelActions } from '@/shared/hooks/useLogsPanel';
import { cn } from '@/shared/lib/utils';
import {
  ScriptFixerDialog,
  type ScriptType,
} from '@/shared/dialogs/scripts/ScriptFixerDialog';
import { ChatToolSummary } from '@vibe/ui/components/ChatToolSummary';
import { ChatTodoList } from '@vibe/ui/components/ChatTodoList';
import {
  ChatFileEntry,
  type ChatFileEntryDiffInput,
} from '@vibe/ui/components/ChatFileEntry';
import { ChatApprovalCard } from '@vibe/ui/components/ChatApprovalCard';
import { ChatUserMessage } from '@vibe/ui/components/ChatUserMessage';
import { formatTurnTiming } from '@/shared/lib/date';
import { ChatAssistantMessage } from '@vibe/ui/components/ChatAssistantMessage';
import { ChatSystemMessage } from '@vibe/ui/components/ChatSystemMessage';
import { ChatThinkingMessage } from '@vibe/ui/components/ChatThinkingMessage';
import { ChatErrorMessage } from '@vibe/ui/components/ChatErrorMessage';
import { ChatScriptEntry } from '@vibe/ui/components/ChatScriptEntry';
import { ChatSubagentEntry } from '@vibe/ui/components/ChatSubagentEntry';
import { ChatAggregatedToolEntries } from '@vibe/ui/components/ChatAggregatedToolEntries';
import { ChatAggregatedDiffEntries } from '@vibe/ui/components/ChatAggregatedDiffEntries';
import { ChatCollapsedThinking } from '@vibe/ui/components/ChatCollapsedThinking';
import { ChatMarkdown } from '@vibe/ui/components/ChatMarkdown';
import {
  DiffViewBody,
  useDiffData,
} from '@vibe/ui/components/PierreConversationDiff';
import {
  isVSCodeWebview,
  openFileInVSCode,
} from '@/integrations/vscode/runtime';
import {
  useDiffViewMode,
  useExpandChatFileChanges,
} from '@/shared/stores/useDiffViewStore';
import type {
  AggregatedPatchGroup,
  AggregatedDiffGroup,
  AggregatedThinkingGroup,
} from '@/shared/hooks/useConversationHistory/types';
import {
  CaretDownIcon,
  FileTextIcon,
  ListMagnifyingGlassIcon,
  GlobeIcon,
  PencilSimpleIcon,
  SpinnerIcon,
} from '@phosphor-icons/react';

type Props = {
  expansionKey: string;
  executionProcessId: string;
  workspaceWithSession: WorkspaceWithSession;
  resetAction: UseResetProcessResult;
  repos: RepoWithTargetBranch[];
  entry: NormalizedEntry | null;
  aggregatedGroup: AggregatedPatchGroup | null;
  aggregatedDiffGroup: AggregatedDiffGroup | null;
  aggregatedThinkingGroup: AggregatedThinkingGroup | null;
  readOnly?: boolean;
  artifactOverrides?: ArtifactReference[];
  /** Assistant message split at its attachments; set by the spaced wrapper. */
  artifactSegments?: PlacedSegment[];
};

type StatusBlockSegment = Extract<ArtifactSegment, { kind: 'status' }>;

type PlacedSegment = {
  segment: ArtifactSegment;
  artifact?: ArtifactReference;
  /** Why the line's file was not attached, when the backend said so. */
  rejected?: string;
};

type FileEditAction = Extract<ActionType, { action: 'file_edit' }>;

/**
 * Generate tool summary text from action type
 */
function getToolSummary(
  entryType: Extract<NormalizedEntry['entry_type'], { type: 'tool_use' }>,
  t: TFunction<'common'>
): string {
  const { action_type, tool_name } = entryType;

  switch (action_type.action) {
    case 'file_read':
      return t('conversation.toolSummary.read', { path: action_type.path });
    case 'image_view':
      return t('conversation.toolSummary.viewedImage', {
        path: action_type.path,
      });
    case 'search':
      return t('conversation.toolSummary.searched', {
        query: action_type.query,
      });
    case 'web_fetch':
      return t('conversation.toolSummary.fetched', { url: action_type.url });
    case 'command_run':
      return action_type.command || t('conversation.toolSummary.ranCommand');
    case 'task_create':
      return t('conversation.toolSummary.createdTask', {
        description: action_type.description,
      });
    case 'todo_management':
      return t('conversation.toolSummary.todoOperation', {
        operation: action_type.operation,
      });
    case 'tool':
      return tool_name || t('conversation.tool');
    default:
      return tool_name || t('conversation.tool');
  }
}

/**
 * Extract the actual tool output from action_type.result
 * The output location depends on the action type:
 * - command_run: result.output
 * - tool: result.value (JSON stringified if object)
 * - others: fall back to entry.content
 */
function getToolOutput(
  entryType: Extract<NormalizedEntry['entry_type'], { type: 'tool_use' }>,
  entryContent: string
): string {
  const { action_type } = entryType;

  switch (action_type.action) {
    case 'command_run':
      return action_type.result?.output ?? entryContent;
    case 'tool':
      if (action_type.result?.value != null) {
        return typeof action_type.result.value === 'string'
          ? action_type.result.value
          : JSON.stringify(action_type.result.value, null, 2);
      }
      return entryContent;
    default:
      return entryContent;
  }
}

/**
 * Extract the command from action_type for command_run actions
 */
function getToolCommand(
  entryType: Extract<NormalizedEntry['entry_type'], { type: 'tool_use' }>
): string | undefined {
  const { action_type } = entryType;

  if (action_type.action === 'command_run') {
    return action_type.command;
  }
  return undefined;
}

/**
 * Render tool_use entry types with appropriate components
 */
function renderToolUseEntry(
  entryType: Extract<NormalizedEntry['entry_type'], { type: 'tool_use' }>,
  entry: NormalizedEntry,
  props: Props,
  t: TFunction<'common'>
): React.ReactNode {
  const {
    expansionKey,
    executionProcessId,
    workspaceWithSession,
    repos,
    readOnly = false,
  } = props;
  const sessionId = workspaceWithSession?.session?.id;
  const { action_type, status } = entryType;

  // File edit - use ChatFileEntry
  if (action_type.action === 'file_edit') {
    const fileEditAction = action_type as FileEditAction;
    return (
      <>
        {fileEditAction.changes.map((change, idx) => (
          <FileEditEntry
            key={idx}
            path={fileEditAction.path}
            change={change}
            expansionKey={`edit:${expansionKey}:${idx}`}
            status={status}
          />
        ))}
      </>
    );
  }

  // Plan presentation - use ChatApprovalCard
  if (action_type.action === 'plan_presentation') {
    // Codex can emit an initial empty plan placeholder before content arrives.
    // Suppress empty cards to avoid duplicate-looking plan boxes.
    if (!action_type.plan.trim()) {
      return null;
    }
    return (
      <PlanEntry
        plan={action_type.plan}
        expansionKey={expansionKey}
        workspaceId={workspaceWithSession?.id}
        sessionId={sessionId}
        status={status}
      />
    );
  }

  // Todo management - use ChatTodoList
  if (action_type.action === 'todo_management') {
    return (
      <TodoManagementEntry
        todos={action_type.todos}
        expansionKey={expansionKey}
      />
    );
  }

  // Task/Subagent - use ChatSubagentEntry
  if (action_type.action === 'task_create') {
    return (
      <SubagentEntry
        description={action_type.description}
        subagentType={action_type.subagent_type}
        result={action_type.result}
        lastActivity={action_type.last_activity}
        durationMs={action_type.duration_ms}
        control={action_type.control}
        executionProcessId={executionProcessId}
        expansionKey={expansionKey}
        status={status}
        workspaceId={workspaceWithSession?.id}
        sessionId={sessionId}
        workspaceWithSession={workspaceWithSession}
        resetAction={props.resetAction}
        repos={repos}
        readOnly={readOnly}
      />
    );
  }

  // Script entries (Setup Script, Cleanup Script, Archive Script, Tool Install Script)
  const scriptToolNames = [
    'Setup Script',
    'Cleanup Script',
    'Archive Script',
    'Tool Install Script',
  ];
  if (
    action_type.action === 'command_run' &&
    scriptToolNames.includes(entryType.tool_name)
  ) {
    const exitCode =
      action_type.result?.exit_status?.type === 'exit_code'
        ? action_type.result.exit_status.code
        : null;

    return (
      <ScriptEntryWithFix
        title={entryType.tool_name}
        command={action_type.command}
        processId={executionProcessId ?? ''}
        exitCode={exitCode}
        status={status}
        workspaceId={workspaceWithSession?.id}
        sessionId={sessionId}
        repos={repos}
        readOnly={readOnly}
      />
    );
  }

  // Inline image (Codex view_image, Claude image reads / tool-result images)
  if (action_type.action === 'image_view') {
    const snapshots = props.artifactOverrides?.filter(
      (artifact) =>
        !!artifact.content_hash &&
        artifact.mime.startsWith('image/') &&
        artifact.mime !== 'image/svg+xml' &&
        artifact.path &&
        (artifact.path === action_type.path ||
          artifact.path.endsWith(`/${action_type.path}`) ||
          action_type.path.endsWith(`/${artifact.path}`))
    );
    return (
      <InlineImageEntry
        path={action_type.path}
        summary={getToolSummary(entryType, t)}
        expansionKey={expansionKey}
        status={status}
        toolName={entryType.tool_name}
        workspaceId={workspaceWithSession?.id}
        sessionId={sessionId}
        artifact={snapshots?.length === 1 ? snapshots[0] : undefined}
        executionProcessId={executionProcessId}
      />
    );
  }

  // Generic tool pending approval - use plan-style card
  if (status.status === 'pending_approval') {
    // Question approvals are rendered via askQuestionMode in SessionChatBoxContainer.
    // Avoid showing a duplicate inline approval card in the conversation timeline.
    if (action_type.action === 'ask_user_question') {
      return null;
    }
    return (
      <GenericToolApprovalEntry
        toolName={entryType.tool_name}
        content={entry.content}
        expansionKey={expansionKey}
        workspaceId={workspaceWithSession?.id}
        sessionId={sessionId}
        status={status}
      />
    );
  }

  // Other tool uses - use ChatToolSummary
  return (
    <ToolSummaryEntry
      summary={getToolSummary(entryType, t)}
      expansionKey={expansionKey}
      status={status}
      content={getToolOutput(entryType, entry.content)}
      toolName={entryType.tool_name}
      command={getToolCommand(entryType)}
      actionType={action_type.action}
    />
  );
}

function DisplayConversationEntry(props: Props) {
  const { t } = useTranslation('common');
  const { capabilities } = useUserSystem();
  const {
    entry,
    aggregatedGroup,
    aggregatedDiffGroup,
    aggregatedThinkingGroup,
    expansionKey,
    executionProcessId,
    workspaceWithSession,
    resetAction,
    readOnly = false,
  } = props;
  const sessionId = workspaceWithSession?.session?.id;
  const executorCanFork = !!(
    workspaceWithSession?.session?.executor &&
    capabilities?.[workspaceWithSession.session.executor]?.includes(
      BaseAgentCapability.SESSION_FORK
    )
  );

  // Handle aggregated groups (consecutive file_read or search entries)
  if (aggregatedGroup) {
    return <AggregatedGroupEntry group={aggregatedGroup} />;
  }

  // Handle aggregated diff groups (consecutive file_edit entries for same file)
  if (aggregatedDiffGroup) {
    return <AggregatedDiffGroupEntry group={aggregatedDiffGroup} />;
  }

  // Handle aggregated thinking groups (thinking entries in previous turns)
  if (aggregatedThinkingGroup) {
    return (
      <AggregatedThinkingGroupEntry
        group={aggregatedThinkingGroup}
        workspaceId={workspaceWithSession?.id}
        sessionId={sessionId}
      />
    );
  }

  // If no entry, return null (shouldn't happen in normal usage)
  if (!entry) {
    return null;
  }

  const entryType = entry.entry_type;

  switch (entryType.type) {
    case 'tool_use':
      return renderToolUseEntry(entryType, entry, props, t);

    case 'user_message':
      return (
        <UserMessageEntry
          content={entry.content}
          expansionKey={expansionKey}
          workspaceId={workspaceWithSession?.id}
          sessionId={sessionId}
          executionProcessId={executionProcessId}
          executorCanFork={executorCanFork}
          resetAction={resetAction}
          readOnly={readOnly}
        />
      );

    case 'assistant_message':
      return (
        <AssistantMessageEntry
          entryKey={expansionKey}
          timestamp={entry.timestamp}
          content={entry.content}
          segments={
            props.artifactSegments ?? [
              { segment: { kind: 'markdown', text: entry.content } },
            ]
          }
          workspaceId={workspaceWithSession?.id}
          sessionId={sessionId}
          executionProcessId={executionProcessId}
          archived={workspaceWithSession.archived}
        />
      );

    case 'system_message':
      return (
        <SystemMessageEntry
          content={entry.content}
          expansionKey={expansionKey}
        />
      );

    case 'thinking':
      return (
        <ChatThinkingMessage
          content={entry.content}
          workspaceId={workspaceWithSession?.id}
          renderMarkdown={({ content, workspaceId, className }) => (
            <AppChatMarkdown
              content={content}
              workspaceId={workspaceId}
              sessionId={sessionId}
              className={className}
              maxWidth={undefined}
            />
          )}
        />
      );

    case 'error_message':
      return (
        <ErrorMessageEntry
          content={entry.content}
          expansionKey={expansionKey}
        />
      );

    case 'next_action':
      // The new design doesn't need the next action bar
      return null;

    case 'token_usage_info':
      // Displayed in the chat header as the context-usage gauge
      return null;

    case 'rate_limit_info':
      // Surfaced in the chat header via the auto-resume control, not inline
      return null;

    case 'user_feedback':
      return (
        <UserFeedbackEntry
          content={entry.content}
          deniedTool={entryType.denied_tool}
          workspaceId={workspaceWithSession?.id}
          sessionId={sessionId}
        />
      );

    case 'user_answered_questions':
      return (
        <UserAnsweredQuestionsEntry
          answers={entryType.answers}
          expansionKey={expansionKey}
        />
      );

    case 'background_tasks_waiting':
      return <BackgroundWaitingEntry tasks={entryType.tasks} />;

    case 'loading':
      return <LoadingEntry />;

    default: {
      // Exhaustive check - TypeScript will error if a case is missing
      const _exhaustiveCheck: never = entryType;
      return _exhaustiveCheck;
    }
  }
}

/**
 * File edit entry with expandable diff
 */
function FileEntryDiffBody({
  diffContent,
}: {
  diffContent: ChatFileEntryDiffInput;
}) {
  const { theme } = useTheme();
  const actualTheme = getActualTheme(theme);
  const diffMode = useDiffViewMode();
  const diffData = useDiffData(diffContent);

  if (!diffData.isValid) {
    return null;
  }

  return (
    <DiffViewBody
      fileDiffMetadata={diffData.fileDiffMetadata}
      unifiedDiff={diffData.unifiedDiff}
      isValid={diffData.isValid}
      hideLineNumbers={diffData.hideLineNumbers}
      theme={actualTheme}
      diffMode={diffMode}
    />
  );
}

function AppChatMarkdown({
  content,
  workspaceId,
  sessionId,
  className,
  maxWidth,
  renderMermaidArtifacts = false,
}: {
  content: string;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  className: string | undefined;
  maxWidth: string | undefined;
  renderMermaidArtifacts?: boolean;
}) {
  const { viewFileInChanges, findMatchingDiffTarget } = useChangesViewActions();
  const handleCodeClick = useCallback(
    (target: { path: string; repoId: string | null }) => {
      viewFileInChanges(target.path, target.repoId);
    },
    [viewFileInChanges]
  );

  return (
    <ChatMarkdown
      content={content}
      workspaceId={workspaceId}
      className={className}
      maxWidth={maxWidth}
      renderContent={({ content, className, workspaceId }) => (
        <WYSIWYGEditor
          value={content}
          disabled
          className={className}
          workspaceId={workspaceId}
          sessionId={sessionId}
          findMatchingDiffTarget={findMatchingDiffTarget}
          onCodeClick={handleCodeClick}
          renderMermaidArtifacts={renderMermaidArtifacts}
        />
      )}
    />
  );
}

function FileEditEntry({
  path,
  change,
  expansionKey,
  status,
}: {
  path: string;
  change: FileEditAction['changes'][number];
  expansionKey: string;
  status: ToolStatus;
}) {
  // Auto-expand when pending approval or when the user opted into expanding
  // chat file changes by default.
  const pendingApproval = status.status === 'pending_approval';
  const expandByDefault = useExpandChatFileChanges();
  const [expanded, toggle] = usePersistedExpanded(
    expansionKey as PersistKey,
    pendingApproval || expandByDefault
  );
  const { theme } = useTheme();
  const actualTheme = getActualTheme(theme);
  const { viewFileInChanges, findMatchingDiffTarget } = useChangesViewActions();
  const FileIcon = useMemo(
    () => getFileIcon(path, actualTheme),
    [path, actualTheme]
  );
  const isVSCode = isVSCodeWebview();

  // Calculate diff stats for edit changes
  const { additions, deletions } = useMemo(() => {
    if (change.action === 'edit' && change.unified_diff) {
      return parseDiffStats(change.unified_diff);
    }
    return { additions: undefined, deletions: undefined };
  }, [change]);

  // For write actions, count as all additions
  const writeAdditions =
    change.action === 'write' ? change.content.split('\n').length : undefined;

  // Build diff content for rendering when expanded
  const diffContent: ChatFileEntryDiffInput | undefined = useMemo(() => {
    if (change.action === 'edit' && change.unified_diff) {
      return {
        type: 'unified',
        path,
        unifiedDiff: change.unified_diff,
        hasLineNumbers: change.has_line_numbers ?? true,
      };
    }
    // For write actions, use content-based diff (empty old, new content)
    if (change.action === 'write' && change.content) {
      return {
        type: 'content',
        oldContent: '',
        newContent: change.content,
        newPath: path,
      };
    }
    return undefined;
  }, [change, path]);
  const diffPreviewData = useDiffData(
    diffContent ?? { type: 'unified', path, unifiedDiff: '' }
  );
  const hasDiffContent = Boolean(diffContent && diffPreviewData.isValid);

  // Only show "open in changes" button if the file exists in current diffs
  const handleOpenInChanges = useCallback(() => {
    const target = findMatchingDiffTarget(path);
    if (!target) return;
    viewFileInChanges(target.path, target.repoId);
  }, [viewFileInChanges, findMatchingDiffTarget, path]);
  const handleOpenInVSCode = useCallback((filename: string) => {
    openFileInVSCode(filename, { openAsDiff: false });
  }, []);

  return (
    <ChatFileEntry
      filename={path}
      additions={additions ?? writeAdditions}
      deletions={deletions}
      expanded={expanded}
      onToggle={toggle}
      status={status}
      fileIcon={FileIcon}
      isVSCode={isVSCode}
      onOpenInVSCode={handleOpenInVSCode}
      diffContent={hasDiffContent ? diffContent : undefined}
      renderDiffBody={
        hasDiffContent
          ? (entryDiffContent) => (
              <FileEntryDiffBody diffContent={entryDiffContent} />
            )
          : undefined
      }
      onOpenInChanges={handleOpenInChanges}
    />
  );
}

/**
 * Plan entry with expandable content
 */
function PlanEntry({
  plan,
  expansionKey,
  workspaceId,
  sessionId,
  status,
}: {
  plan: string;
  expansionKey: string;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  status: ToolStatus;
}) {
  const { t } = useTranslation('common');
  // Expand plans by default when pending approval
  const pendingApproval = status.status === 'pending_approval';
  const [expanded, toggle] = usePersistedExpanded(
    `plan:${expansionKey}`,
    pendingApproval
  );

  // Extract title from plan content (first line or default)
  const title = useMemo(() => {
    const firstLine = plan.split('\n')[0];
    // Remove markdown heading markers
    const cleanTitle = firstLine.replace(/^#+\s*/, '').trim();
    return cleanTitle || t('conversation.plan');
  }, [plan, t]);

  return (
    <ChatApprovalCard
      title={title}
      content={plan}
      expanded={expanded}
      onToggle={toggle}
      workspaceId={workspaceId}
      status={status}
      renderMarkdown={({ content, workspaceId }) => (
        <AppChatMarkdown
          content={content}
          workspaceId={workspaceId}
          sessionId={sessionId}
          className={undefined}
          maxWidth={undefined}
        />
      )}
    />
  );
}

/**
 * Generic tool approval entry - renders with plan-style card when pending approval
 */
function GenericToolApprovalEntry({
  toolName,
  content,
  expansionKey,
  workspaceId,
  sessionId,
  status,
}: {
  toolName: string;
  content: string;
  expansionKey: string;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  status: ToolStatus;
}) {
  const [expanded, toggle] = usePersistedExpanded(
    `tool:${expansionKey}`,
    true // auto-expand for pending approval
  );

  return (
    <ChatApprovalCard
      title={toolName}
      content={content}
      expanded={expanded}
      onToggle={toggle}
      workspaceId={workspaceId}
      status={status}
      renderMarkdown={({ content, workspaceId }) => (
        <AppChatMarkdown
          content={content}
          workspaceId={workspaceId}
          sessionId={sessionId}
          className={undefined}
          maxWidth={undefined}
        />
      )}
    />
  );
}

/**
 * User message entry with expandable content
 */
function UserMessageEntry({
  content,
  expansionKey,
  workspaceId,
  sessionId,
  executionProcessId,
  executorCanFork,
  resetAction,
  readOnly,
}: {
  content: string;
  expansionKey: string;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  executionProcessId: string | undefined;
  executorCanFork: boolean;
  resetAction: UseResetProcessResult;
  readOnly: boolean;
}) {
  const { t } = useTranslation('common');
  const [expanded, toggle] = usePersistedExpanded(`user:${expansionKey}`, true);
  const { startEdit, isEntryGreyed, isInEditMode } = useMessageEditContext();
  const { resetProcess, canResetProcess, isResetPending } = resetAction;
  const timing = useTurnTiming(expansionKey, executionProcessId);

  const isGreyed = isEntryGreyed(expansionKey);

  const handleEdit = () => {
    if (executionProcessId) {
      startEdit(expansionKey, executionProcessId, content);
    }
  };

  const handleReset = () => {
    if (executionProcessId) {
      resetProcess(executionProcessId);
    }
  };

  // Only show actions when we have a process ID and not already in edit mode.
  // A pending-send placeholder has no server row to retry/reset against.
  const canShowActions =
    !readOnly &&
    !!executionProcessId &&
    !isPendingProcessId(executionProcessId) &&
    !isInEditMode &&
    !isResetPending;
  // Edit/retry/reset is not supported when the executor doesn't have the fork capability
  const canEdit =
    canShowActions && executorCanFork && canResetProcess(executionProcessId);

  return (
    <ChatUserMessage
      content={content}
      expanded={expanded}
      onToggle={toggle}
      workspaceId={workspaceId}
      onEdit={canEdit ? handleEdit : undefined}
      onReset={canEdit ? handleReset : undefined}
      isGreyed={isGreyed}
      meta={timing?.text}
      metaTooltip={
        timing && (
          <dl className="grid grid-cols-[auto_auto] gap-x-base gap-y-half tabular-nums">
            <dt className="text-low">{t('conversation.timing.sent')}</dt>
            <dd>{timing.sentAt}</dd>
            {timing.finishedAt && (
              <>
                <dt className="text-low">
                  {t('conversation.timing.finished')}
                </dt>
                <dd>{timing.finishedAt}</dd>
              </>
            )}
            {timing.elapsed && (
              <>
                <dt className="text-low">{t('conversation.timing.elapsed')}</dt>
                <dd>{timing.elapsed}</dd>
              </>
            )}
          </dl>
        )
      }
      renderMarkdown={({ content, workspaceId }) => (
        <AppChatMarkdown
          content={content}
          workspaceId={workspaceId}
          sessionId={sessionId}
          className={undefined}
          maxWidth={undefined}
        />
      )}
    />
  );
}

/**
 * Sent / finished / elapsed for the turn a synthetic user prompt opened
 * (`{processId}:user`, see conversation-row-model). Only the prompt echoed
 * after a setup script belongs to a script process; its answer is the first
 * coding-agent process created after it, so timing looks that one up.
 * Ticks once a second while the agent is still running.
 */
function useTurnTiming(
  expansionKey: string,
  executionProcessId: string | undefined
) {
  const processesCtx = useContext(ExecutionProcessesContext);
  const own =
    executionProcessId && expansionKey === `${executionProcessId}:user`
      ? processesCtx?.executionProcessesByIdAll[executionProcessId]
      : undefined;
  const visible = processesCtx?.executionProcessesVisible;
  const turn = useMemo(() => {
    // A failed/killed setup never starts its chained agent, so any later
    // agent run answers a different prompt.
    if (
      !own ||
      own.run_reason === 'codingagent' ||
      own.status !== ExecutionProcessStatus.completed
    )
      return own;
    const ownCreated = Date.parse(own.created_at);
    return visible
      ?.filter(
        (p) =>
          p.run_reason === 'codingagent' &&
          Date.parse(p.created_at) >= ownCreated
      )
      .sort((a, b) => Date.parse(a.created_at) - Date.parse(b.created_at))[0];
  }, [own, visible]);
  // Before the agent process exists (setup still running / failed), the
  // script process itself bounds the turn.
  const active = turn ?? own;
  const running = active?.status === ExecutionProcessStatus.running;
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!running) return;
    setNow(Date.now());
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [running]);
  if (!own) return null;
  return formatTurnTiming(
    own.started_at,
    active?.completed_at ?? null,
    running ? now : null
  );
}

/**
 * User feedback entry for denied tool calls
 */
function UserFeedbackEntry({
  content,
  deniedTool,
  workspaceId,
  sessionId,
}: {
  content: string;
  deniedTool: string;
  workspaceId: string | undefined;
  sessionId: string | undefined;
}) {
  const { t } = useTranslation('common');

  return (
    <div className="py-2">
      <div className="bg-background px-4 py-2 text-sm border-y border-dashed">
        <div
          className="text-xs mb-1 opacity-70"
          style={{ color: 'hsl(var(--destructive))' }}
        >
          {t('conversation.deniedByUser', { toolName: deniedTool })}
        </div>
        <WYSIWYGEditor
          value={content}
          disabled
          className="whitespace-pre-wrap break-words flex flex-col gap-1 font-light py-3"
          workspaceId={workspaceId}
          sessionId={sessionId}
        />
      </div>
    </div>
  );
}

/**
 * User answered questions entry with expandable Q&A list
 */
function UserAnsweredQuestionsEntry({
  answers,
  expansionKey,
}: {
  answers: Extract<
    NormalizedEntry['entry_type'],
    { type: 'user_answered_questions' }
  >['answers'];
  expansionKey: string;
}) {
  const { t } = useTranslation('common');
  const [expanded, toggle] = usePersistedExpanded(
    `entry:${expansionKey}`,
    false
  );

  return (
    <div className="py-2">
      <div className="bg-background px-4 py-2 text-sm border-y border-dashed">
        <button
          onClick={() => toggle()}
          className="flex items-center gap-1 text-xs opacity-70 w-full cursor-pointer"
        >
          <CaretDownIcon
            className={cn(
              'size-3 transition-transform',
              !expanded && '-rotate-90'
            )}
          />
          <span>
            {t('askQuestion.answeredCount', { count: answers.length })}
          </span>
        </button>
        {expanded &&
          answers.map((qa, i) => (
            <div key={i} className="mt-2">
              <div className="font-semibold text-sm">{qa.question}</div>
              <div className="text-sm font-light">{qa.answer.join(', ')}</div>
            </div>
          ))}
      </div>
    </div>
  );
}

/**
 * Loading placeholder entry
 */
function LoadingEntry() {
  return (
    <div className="px-4 py-2 text-sm">
      <div className="flex animate-pulse space-x-2 items-center">
        <div className="size-3 bg-foreground/10" />
        <div className="flex-1 h-3 bg-foreground/10" />
        <div className="flex-1 h-3" />
        <div className="flex-1 h-3" />
      </div>
    </div>
  );
}

/**
 * Inline notice shown while the turn is held open waiting for the agent's
 * `run_in_background` task(s) to finish. Without it the user only sees the
 * process spinning with no indication of *why* it hasn't ended.
 */
function BackgroundWaitingEntry({ tasks }: { tasks: string[] }) {
  const { t } = useTranslation('common');
  return (
    <div className="px-4 py-2 text-sm text-low">
      <div className="flex items-center gap-2">
        <SpinnerIcon className="size-icon-sm animate-spin flex-shrink-0" />
        <span>{t('conversation.backgroundWaiting')}</span>
      </div>
      {tasks.length > 0 && (
        <ul className="mt-1 ml-6 list-disc space-y-0.5">
          {tasks.map((task, i) => (
            <li key={i} className="font-ibm-plex-mono text-xs truncate">
              {task}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

const EMPTY_ARTIFACTS: ArtifactReference[] = [];

/**
 * Assistant message entry. Attachment lines become their artifact preview at
 * that point of the reply; unregistered lines stay ordinary markdown.
 */
function AssistantMessageEntry({
  entryKey,
  timestamp,
  content,
  segments,
  workspaceId,
  sessionId,
  executionProcessId,
  archived,
}: {
  entryKey: string;
  /** When the message was written, if the executor reports it. */
  timestamp: string | null;
  content: string;
  segments: PlacedSegment[];
  workspaceId: string | undefined;
  sessionId: string | undefined;
  executionProcessId: string;
  archived: boolean;
}) {
  const { t } = useTranslation('common');
  const hostId = useHostId();
  // A block left open by a killed or finished process, or by a message the
  // agent moved on from, is not being written. The chip is dated by its
  // message when the executor reports a time, else by the turn.
  const process = useContext(ExecutionProcessesContext)
    ?.executionProcessesByIdAll[executionProcessId];
  const writingKey = useWritingStatusKey();
  const processRunning =
    process?.status === ExecutionProcessStatus.running &&
    (writingKey === undefined || writingKey === entryKey);
  const chipTime =
    timestamp ?? process?.completed_at ?? process?.started_at ?? null;
  const parts: (
    | string
    | ArtifactReference
    | StatusBlockSegment
    | { kind: 'managed'; id: string }
    | { kind: 'rejected'; reason: string }
  )[] = [];
  for (const { segment, artifact, rejected } of segments) {
    const managed =
      segment.kind === 'file' ? drawerArtifactId(segment.path) : null;
    if (managed && workspaceId && sessionId) {
      parts.push({ kind: 'managed', id: managed });
      continue;
    }
    if (artifact && workspaceId && sessionId) {
      parts.push(artifact);
      continue;
    }
    // The summary block is workspace state; the chat keeps only a marker.
    if (segment.kind === 'status') {
      parts.push(segment);
      continue;
    }
    const text = segment.kind === 'markdown' ? segment.text : segment.raw;
    const last = parts.at(-1);
    if (typeof last === 'string') parts[parts.length - 1] = `${last}\n${text}`;
    else parts.push(text);
    if (rejected) parts.push({ kind: 'rejected', reason: rejected });
  }
  return (
    <ChatAssistantMessage
      content={content}
      workspaceId={workspaceId}
      renderMarkdown={({ workspaceId }) =>
        parts.map((part, index) =>
          typeof part === 'string' ? (
            <AppChatMarkdown
              key={index}
              content={part}
              workspaceId={workspaceId}
              sessionId={sessionId}
              className={undefined}
              maxWidth={undefined}
              renderMermaidArtifacts
            />
          ) : 'kind' in part && part.kind === 'managed' ? (
            <DrawerArtifact
              key={index}
              id={part.id}
              workspaceId={workspaceId!}
              sessionId={sessionId!}
              hostId={hostId}
              archived={archived}
            />
          ) : 'kind' in part && part.kind === 'rejected' ? (
            <p key={index} role="status" className="text-low text-sm">
              {t('artifacts.notAttached', { reason: part.reason })}
            </p>
          ) : 'kind' in part ? (
            // An empty block (a fence just opened) says nothing yet.
            part.text ? (
              <StatusNoteChip
                key={index}
                headline={statusFirstSentence(part.text)}
                writing={!part.closed && processRunning}
                time={chipTime ? formatClock(chipTime) : undefined}
              />
            ) : null
          ) : (
            // The same file may be attached on two lines of one message.
            <ArtifactCards
              key={index}
              artifacts={[part]}
              processId={executionProcessId}
              workspaceId={workspaceId!}
              sessionId={sessionId!}
            />
          )
        )
      }
    />
  );
}

/**
 * Tool summary entry with collapsible content for multi-line summaries
 */
function ToolSummaryEntry({
  summary,
  expansionKey,
  status,
  content,
  toolName,
  command,
  actionType,
}: {
  summary: string;
  expansionKey: string;
  status: ToolStatus;
  content: string;
  toolName: string;
  command: string | undefined;
  actionType: string;
}) {
  const [expanded, toggle] = usePersistedExpanded(
    `tool:${expansionKey}`,
    false
  );
  const { viewToolContentInPanel } = useLogsPanelActions();
  const textRef = useRef<HTMLSpanElement>(null);
  const [isTruncated, setIsTruncated] = useState(false);

  useLayoutEffect(() => {
    const el = textRef.current;
    if (el && !expanded) {
      setIsTruncated(el.scrollWidth > el.clientWidth);
    }
  }, [summary, expanded]);

  // Any tool with output can open the logs panel
  const hasOutput = content && content.trim().length > 0;

  const handleViewContent = useCallback(() => {
    viewToolContentInPanel(toolName, content, command);
  }, [viewToolContentInPanel, toolName, content, command]);

  return (
    <ChatToolSummary
      ref={textRef}
      summary={summary}
      expanded={expanded}
      onToggle={toggle}
      status={status}
      onViewContent={hasOutput ? handleViewContent : undefined}
      toolName={toolName}
      isTruncated={isTruncated}
      actionType={actionType}
    />
  );
}

/**
 * Inline image the agent viewed or produced (Codex view_image, Claude image
 * reads and tool-result images). Fetches the bytes through the host-aware
 * workspace image endpoint (works in local and remote web) and opens the
 * existing preview dialog on click. Falls back to a plain tool-summary row
 * when the image can't be served (absolute path outside the workspace,
 * deleted file, disallowed type, …).
 */
function InlineImageEntry({
  path,
  summary,
  expansionKey,
  status,
  toolName,
  workspaceId,
  sessionId,
  artifact,
  executionProcessId,
}: {
  path: string;
  summary: string;
  expansionKey: string;
  status: ToolStatus;
  toolName: string;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  artifact?: ArtifactReference;
  executionProcessId: string;
}) {
  const hostId = useHostId();
  const servable =
    !!workspaceId &&
    !!sessionId &&
    (!!artifact ||
      (!path.startsWith('/') && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(path)));

  const query = useQuery({
    queryKey: [
      'workspace-path-image',
      workspaceId,
      sessionId,
      path,
      hostId ?? null,
      artifact?.content_hash,
      artifact?.id,
    ],
    queryFn: async ({ signal }) =>
      artifact
        ? new Blob(
            [
              await artifactsApi.content(
                executionProcessId,
                workspaceId!,
                sessionId!,
                artifact.id,
                hostId,
                artifact.content_hash ?? undefined,
                signal
              ),
            ],
            { type: artifact.mime }
          )
        : attachmentsApi.fetchWorkspaceImageBlob(
            workspaceId!,
            sessionId!,
            path,
            hostId
          ),
    enabled: servable,
    staleTime: 4 * 60 * 1000,
  });

  const blob = query.data ?? null;
  const [imageUrl, setImageUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!blob) {
      setImageUrl(null);
      return;
    }
    const objectUrl = URL.createObjectURL(blob);
    setImageUrl(objectUrl);
    return () => URL.revokeObjectURL(objectUrl);
  }, [blob]);

  const fileName = path.split('/').pop() || path;

  if (!servable || (!query.isLoading && !blob)) {
    return (
      <ToolSummaryEntry
        summary={summary}
        expansionKey={expansionKey}
        status={status}
        content={path}
        toolName={toolName}
        command={undefined}
        actionType="image_view"
      />
    );
  }

  return (
    <div className="py-1">
      {imageUrl ? (
        <img
          src={imageUrl}
          alt={fileName}
          title={path}
          className="max-w-full max-h-[640px] rounded border border-border object-contain cursor-zoom-in"
          loading="lazy"
          onClick={() =>
            ImagePreviewDialog.show({
              imageUrl,
              imageBlob: blob ?? undefined,
              altText: path,
              fileName,
              format: /\.([a-zA-Z0-9]+)$/.exec(fileName)?.[1],
              sizeBytes: blob ? BigInt(blob.size) : null,
            })
          }
        />
      ) : (
        <div className="h-24 w-40 rounded border border-border bg-muted animate-pulse" />
      )}
    </div>
  );
}

/**
 * Todo management entry with expandable list of todos
 */
function TodoManagementEntry({
  todos,
  expansionKey,
}: {
  todos: TodoItem[];
  expansionKey: string;
}) {
  const [expanded, toggle] = usePersistedExpanded(
    `todo:${expansionKey}`,
    false
  );

  return <ChatTodoList todos={todos} expanded={expanded} onToggle={toggle} />;
}

/** Rebuild the plain control target from the flattened control blob. */
export function subagentControlTarget(
  control: SubagentControl
): SubagentControlTarget {
  return control.executor === 'codex'
    ? { executor: 'codex', thread_id: control.thread_id }
    : {
        executor: 'claude_code',
        task_id: control.task_id,
        output_file: control.output_file,
      };
}

/**
 * Subagent/Task entry with expandable output
 */
function SubagentEntry({
  description,
  subagentType,
  result,
  lastActivity,
  durationMs,
  control,
  executionProcessId,
  expansionKey,
  status,
  workspaceId,
  sessionId,
  workspaceWithSession,
  resetAction,
  repos,
  readOnly,
}: {
  description: string;
  subagentType: string | null | undefined;
  result: ToolResult | null | undefined;
  lastActivity: string | null | undefined;
  durationMs: number | null | undefined;
  control: SubagentControl | null | undefined;
  executionProcessId: string;
  expansionKey: string;
  status: ToolStatus;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  workspaceWithSession: WorkspaceWithSession;
  resetAction: UseResetProcessResult;
  repos: RepoWithTargetBranch[];
  readOnly: boolean;
}) {
  // Only auto-expand if there's a result to show
  const hasResult = Boolean(result?.value);
  const [expanded, toggle] = usePersistedExpanded(
    `subagent:${expansionKey}`,
    false
  );
  const hostId = useHostId();
  const changesViewActions = useChangesViewActions();
  const changesViewActionsRef = useRef(changesViewActions);
  changesViewActionsRef.current = changesViewActions;
  // Tolerate missing provider (entries rendered outside the chat shell): no
  // process info means no stop button, never a crash.
  const processesCtx = useContext(ExecutionProcessesContext);
  const processRunning =
    processesCtx?.executionProcessesByIdAll[executionProcessId]?.status ===
    ExecutionProcessStatus.running;
  const liveRef = useRef(processRunning && status.status === 'created');
  liveRef.current = processRunning && status.status === 'created';
  useEffect(() => () => void (liveRef.current = false), []);
  const [stopping, setStopping] = useState(false);
  const [stopError, setStopError] = useState<string>();

  const handleOpenTranscript = useCallback(() => {
    if (!control) return;
    void import('@/shared/dialogs/SubagentTranscriptDialog').then(
      ({ SubagentTranscriptDialog }) =>
        SubagentTranscriptDialog.show({
          processId: executionProcessId,
          target: subagentControlTarget(control),
          title: description,
          hostId,
          isLive: () => liveRef.current,
          workspaceWithSession,
          resetAction,
          repos,
          changesViewActions: {
            viewFileInChanges: (...args) =>
              changesViewActionsRef.current.viewFileInChanges(...args),
            findMatchingDiffTarget: (...args) =>
              changesViewActionsRef.current.findMatchingDiffTarget(...args),
          },
        })
    );
  }, [
    control,
    executionProcessId,
    description,
    hostId,
    workspaceWithSession,
    resetAction,
    repos,
  ]);

  const handleStop = useCallback(async () => {
    if (!control || stopping) return;
    setStopping(true);
    setStopError(undefined);
    try {
      await executionProcessesApi.stopSubagent(
        executionProcessId,
        subagentControlTarget(control),
        hostId
      );
      // The entry flips to failed/interrupted via the log stream; keep the
      // button disabled meanwhile.
    } catch (err) {
      console.error('Failed to stop subagent:', err);
      setStopError(err instanceof Error ? err.message : String(err));
      setStopping(false);
    }
  }, [control, stopping, executionProcessId, hostId]);

  // Stop only makes sense while this activity still runs inside a live
  // process; transcripts stay available after exit.
  const showStop = Boolean(
    !readOnly &&
      control?.can_stop &&
      status.status === 'created' &&
      processRunning &&
      !stopping
  );

  return (
    <ChatSubagentEntry
      description={description}
      subagentType={subagentType}
      result={result}
      lastActivity={lastActivity}
      durationMs={durationMs}
      expanded={expanded}
      onToggle={hasResult ? toggle : undefined}
      onOpenTranscript={
        control?.can_open_transcript ? handleOpenTranscript : undefined
      }
      onStop={showStop ? handleStop : undefined}
      stopError={stopError}
      status={status}
      workspaceId={workspaceId}
      renderMarkdown={({ content, workspaceId }) => (
        <AppChatMarkdown
          content={content}
          workspaceId={workspaceId}
          sessionId={sessionId}
          className={undefined}
          maxWidth={undefined}
        />
      )}
    />
  );
}

/**
 * System message entry with expandable content
 */
function SystemMessageEntry({
  content,
  expansionKey,
}: {
  content: string;
  expansionKey: string;
}) {
  const [expanded, toggle] = usePersistedExpanded(
    `system:${expansionKey}`,
    false
  );

  return (
    <ChatSystemMessage
      content={content}
      expanded={expanded}
      onToggle={toggle}
    />
  );
}

/**
 * Script entry with fix button for failed scripts
 */
function ScriptEntryWithFix({
  title,
  command,
  processId,
  exitCode,
  status,
  workspaceId,
  sessionId,
  repos,
  readOnly,
}: {
  title: string;
  command?: string;
  processId: string;
  exitCode: number | null;
  status: ToolStatus;
  workspaceId: string | undefined;
  sessionId: string | undefined;
  repos: RepoWithTargetBranch[];
  readOnly: boolean;
}) {
  const { viewProcessInPanel } = useLogsPanelActions();
  const hostId = useHostId();

  const reposRef = useRef(repos);
  reposRef.current = repos;

  const handleFix = useCallback(() => {
    const currentRepos = reposRef.current;
    if (!workspaceId || currentRepos.length === 0) return;

    // Determine script type based on title
    const scriptType: ScriptType =
      title === 'Setup Script'
        ? 'setup'
        : title === 'Cleanup Script'
          ? 'cleanup'
          : title === 'Archive Script'
            ? 'archive'
            : 'dev_server';

    ScriptFixerDialog.show({
      scriptType,
      repos: currentRepos,
      workspaceId,
      sessionId,
      initialRepoId: currentRepos.length === 1 ? currentRepos[0].id : undefined,
      hostId,
    });
  }, [title, workspaceId, sessionId, hostId]);

  // Only show fix button if we have the necessary context
  const canFix = !readOnly && workspaceId && repos.length > 0;

  return (
    <ChatScriptEntry
      title={title}
      command={command}
      processId={processId}
      exitCode={exitCode}
      status={status}
      onViewProcess={viewProcessInPanel}
      onFix={canFix ? handleFix : undefined}
    />
  );
}

/**
 * Error message entry with expandable content
 */
function ErrorMessageEntry({
  content,
  expansionKey,
}: {
  content: string;
  expansionKey: string;
}) {
  const [expanded, toggle] = usePersistedExpanded(
    `error:${expansionKey}`,
    false
  );

  return (
    <ChatErrorMessage content={content} expanded={expanded} onToggle={toggle} />
  );
}

/**
 * Aggregated group entry for consecutive file_read, search, or web_fetch entries
 */
function AggregatedGroupEntry({ group }: { group: AggregatedPatchGroup }) {
  const { viewToolContentInPanel } = useLogsPanelActions();
  const [expanded, toggle] = usePersistedExpanded(
    `tool:${group.patchKey}`,
    false
  );
  const [isHovered, setIsHovered] = useState(false);

  // Extract summary and status from each entry in the group
  const aggregatedEntries = useMemo(() => {
    return group.entries.map((patchEntry) => {
      if (patchEntry.type !== 'NORMALIZED_ENTRY') {
        return {
          summary: '',
          status: undefined,
          expansionKey: patchEntry.patchKey,
          content: '',
          toolName: '',
        };
      }

      const entryType = patchEntry.content.entry_type;
      if (entryType.type !== 'tool_use') {
        return {
          summary: '',
          status: undefined,
          expansionKey: patchEntry.patchKey,
          content: '',
          toolName: '',
        };
      }

      const { action_type, status, tool_name } = entryType;
      let summary = '';
      let content = patchEntry.content.content;
      let command: string | undefined;
      if (action_type.action === 'file_read') {
        summary = action_type.path;
      } else if (action_type.action === 'search') {
        summary = action_type.query;
      } else if (action_type.action === 'web_fetch') {
        summary = action_type.url;
      } else if (action_type.action === 'command_run') {
        summary = action_type.command;
        command = action_type.command;
        content = action_type.result?.output ?? '';
      }

      return {
        summary,
        status,
        expansionKey: patchEntry.patchKey,
        content,
        toolName: tool_name,
        command,
      };
    });
  }, [group.entries]);

  const handleViewContent = useCallback(
    (index: number) => {
      const entry = aggregatedEntries[index];
      if (entry && entry.content) {
        viewToolContentInPanel(entry.toolName, entry.content, entry.command);
      }
    },
    [aggregatedEntries, viewToolContentInPanel]
  );

  const handleToggle = useCallback(() => {
    toggle();
  }, [toggle]);

  const handleHoverChange = useCallback((hovered: boolean) => {
    setIsHovered(hovered);
  }, []);

  // Get the label, icon, and unit based on aggregation type
  const getDisplayProps = () => {
    switch (group.aggregationType) {
      case 'file_read':
        return { label: 'Read', icon: FileTextIcon, unit: 'file' };
      case 'search':
        return { label: 'Search', icon: ListMagnifyingGlassIcon, unit: 'file' };
      case 'web_fetch':
        return { label: 'Fetched', icon: GlobeIcon, unit: 'URL' };
      case 'command_run_read':
        return { label: 'Read', icon: FileTextIcon, unit: 'command' };
      case 'command_run_search':
        return {
          label: 'Search',
          icon: ListMagnifyingGlassIcon,
          unit: 'command',
        };
      case 'command_run_edit':
        return { label: 'Edit', icon: PencilSimpleIcon, unit: 'command' };
      case 'command_run_fetch':
        return { label: 'Fetch', icon: GlobeIcon, unit: 'command' };
    }
  };
  const { label, icon, unit } = getDisplayProps();

  return (
    <ChatAggregatedToolEntries
      entries={aggregatedEntries}
      expanded={expanded}
      isHovered={isHovered}
      onToggle={handleToggle}
      onHoverChange={handleHoverChange}
      onViewContent={handleViewContent}
      label={label}
      icon={icon}
      unit={unit}
    />
  );
}

/**
 * Aggregated thinking group entry for thinking entries in previous turns
 */
function AggregatedThinkingGroupEntry({
  group,
  workspaceId,
  sessionId,
}: {
  group: AggregatedThinkingGroup;
  workspaceId: string | undefined;
  sessionId: string | undefined;
}) {
  const [expanded, toggle] = usePersistedExpanded(
    `entry:${group.patchKey}`,
    false
  );
  const [isHovered, setIsHovered] = useState(false);

  // Extract thinking entries from the group
  const thinkingEntries = useMemo(() => {
    return group.entries
      .filter((entry) => entry.type === 'NORMALIZED_ENTRY')
      .map((entry) => ({
        content: entry.type === 'NORMALIZED_ENTRY' ? entry.content.content : '',
        expansionKey: entry.patchKey,
      }));
  }, [group.entries]);

  const handleToggle = useCallback(() => {
    toggle();
  }, [toggle]);

  const handleHoverChange = useCallback((hovered: boolean) => {
    setIsHovered(hovered);
  }, []);

  return (
    <ChatCollapsedThinking
      entries={thinkingEntries}
      expanded={expanded}
      isHovered={isHovered}
      onToggle={handleToggle}
      onHoverChange={handleHoverChange}
      workspaceId={workspaceId}
      renderMarkdown={({ content, workspaceId, className }) => (
        <AppChatMarkdown
          content={content}
          workspaceId={workspaceId}
          sessionId={sessionId}
          className={className}
          maxWidth={undefined}
        />
      )}
    />
  );
}

function AggregatedDiffGroupEntry({ group }: { group: AggregatedDiffGroup }) {
  const { theme } = useTheme();
  const actualTheme = getActualTheme(theme);
  const { viewFileInChanges, findMatchingDiffTarget } = useChangesViewActions();
  const expandByDefault = useExpandChatFileChanges();
  const [expanded, toggle] = usePersistedExpanded(
    `diff:${group.patchKey}`,
    expandByDefault
  );
  const [isHovered, setIsHovered] = useState(false);
  const FileIcon = useMemo(
    () => getFileIcon(group.filePath, actualTheme),
    [group.filePath, actualTheme]
  );
  const isVSCode = isVSCodeWebview();

  // Extract change data and status from each entry
  const aggregatedDiffEntries = useMemo(() => {
    return group.entries.flatMap((patchEntry, entryIdx) => {
      if (patchEntry.type !== 'NORMALIZED_ENTRY') {
        return [];
      }

      const entryType = patchEntry.content.entry_type;
      if (entryType.type !== 'tool_use') {
        return [];
      }

      const { action_type, status } = entryType;
      if (action_type.action !== 'file_edit') {
        return [];
      }

      // Each file_edit entry can have multiple changes
      return action_type.changes.map((change, changeIdx) => ({
        change,
        status,
        expansionKey: `${patchEntry.patchKey}:${entryIdx}:${changeIdx}`,
      }));
    });
  }, [group.entries]);

  const handleToggle = useCallback(() => {
    toggle();
  }, [toggle]);

  const handleHoverChange = useCallback((hovered: boolean) => {
    setIsHovered(hovered);
  }, []);

  const handleOpenInChanges = useCallback(() => {
    const target = findMatchingDiffTarget(group.filePath);
    if (!target) return;
    viewFileInChanges(target.path, target.repoId);
  }, [viewFileInChanges, findMatchingDiffTarget, group.filePath]);
  const handleOpenInVSCode = useCallback((filePath: string) => {
    openFileInVSCode(filePath, { openAsDiff: false });
  }, []);

  return (
    <ChatAggregatedDiffEntries
      filePath={group.filePath}
      entries={aggregatedDiffEntries}
      expanded={expanded}
      isHovered={isHovered}
      onToggle={handleToggle}
      onHoverChange={handleHoverChange}
      onOpenInChanges={handleOpenInChanges}
      fileIcon={FileIcon}
      isVSCode={isVSCode}
      onOpenInVSCode={handleOpenInVSCode}
      renderDiffBody={({ diffContent }) =>
        diffContent ? <FileEntryDiffBody diffContent={diffContent} /> : null
      }
    />
  );
}

const DisplayConversationEntrySpaced = (props: Props) => {
  const { isEntryGreyed } = useMessageEditContext();
  const isGreyed = isEntryGreyed(props.expansionKey);
  const sessionId = props.workspaceWithSession.session?.id;
  const artifacts = useExecutionArtifacts(
    props.executionProcessId,
    props.workspaceWithSession.id,
    sessionId,
    props.artifactOverrides === undefined
  );
  const entryKeys = new Set(
    (
      props.aggregatedGroup?.entries ??
      props.aggregatedDiffGroup?.entries ??
      []
    ).map((entry) => entry.patchKey)
  );
  entryKeys.add(props.expansionKey);
  // Child-owned artifacts belong under the parent's subagent entry.
  const scopes = new Set(
    [
      props.entry,
      ...(props.aggregatedGroup?.entries ?? []).map((entry) =>
        entry.type === 'NORMALIZED_ENTRY' ? entry.content : null
      ),
    ].flatMap((entry) =>
      entry?.entry_type.type === 'tool_use' &&
      entry.entry_type.action_type.action === 'task_create' &&
      entry.entry_type.action_type.control
        ? [
            subagentScope(
              subagentControlTarget(entry.entry_type.action_type.control)
            ),
          ]
        : []
    )
  );
  const all =
    props.artifactOverrides ?? artifacts.data?.artifacts ?? EMPTY_ARTIFACTS;
  const owned =
    props.artifactOverrides ??
    (artifacts.data?.artifacts ?? []).filter((artifact) =>
      artifact.source_scope
        ? scopes.has(artifact.source_scope)
        : artifact.source_entry !== null &&
          entryKeys.has(`${props.executionProcessId}:${artifact.source_entry}`)
    );
  const entryContent =
    props.entry?.entry_type.type === 'assistant_message'
      ? props.entry.content
      : undefined;
  const segments = useMemo(
    () =>
      entryContent === undefined ? [] : splitArtifactSegments(entryContent),
    [entryContent]
  );
  const warnings = artifacts.data?.warnings ?? [];
  const placed = segments.map((segment) => {
    const artifact = findSegmentArtifact(segment, all, owned);
    const rejected = artifact ? undefined : segmentRejection(segment, warnings);
    return { segment, artifact, rejected };
  });
  // The message body renders these at their attachment line already.
  const consumed = new Set(placed.map(({ artifact }) => artifact?.id));
  const matching = owned.filter((artifact) => !consumed.has(artifact.id));

  return (
    <div
      className={cn(
        'py-base px-double',
        isGreyed && 'opacity-50 pointer-events-none'
      )}
    >
      <DisplayConversationEntry
        {...props}
        artifactOverrides={all}
        artifactSegments={placed}
      />
      {sessionId && (
        <ArtifactCards
          artifacts={matching}
          processId={props.executionProcessId}
          workspaceId={props.workspaceWithSession.id}
          sessionId={sessionId}
        />
      )}
    </div>
  );
};

export default DisplayConversationEntrySpaced;
