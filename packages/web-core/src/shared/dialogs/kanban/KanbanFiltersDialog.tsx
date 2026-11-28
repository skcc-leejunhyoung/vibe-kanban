import { useCallback, useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import {
  SortAscendingIcon,
  SortDescendingIcon,
  TagIcon,
  FlagIcon,
  UsersIcon,
  XIcon,
} from '@phosphor-icons/react';
import type {
  IssuePriority,
  ProjectMilestone,
  ProjectStatus,
  Tag,
} from 'shared/remote-types';
import type { OrganizationMemberWithProfile } from 'shared/types';
import { cn } from '@/shared/lib/utils';
import {
  KANBAN_ASSIGNEE_FILTER_VALUES,
  KANBAN_MILESTONE_FILTER_VALUES,
  type KanbanFilterState,
  type KanbanSortField,
} from '@/shared/stores/useUiPreferencesStore';
import {
  buildTreeFromSimpleFilters,
  type AdvancedFilter,
} from '@/shared/filters/filterTree';
import { FilterTreeEditor } from '@/shared/dialogs/kanban/FilterTreeEditor';
import { UserAvatar } from '@vibe/ui/components/UserAvatar';
import { KanbanAssignee } from '@vibe/ui/components/KanbanAssignee';
import { Badge } from '@vibe/ui/components/Badge';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@vibe/ui/components/Dialog';
import { Switch } from '@vibe/ui/components/Switch';
import { PrimaryButton } from '@vibe/ui/components/PrimaryButton';
import { AssigneeSelectionDialog } from '@/shared/dialogs/kanban/AssigneeSelectionDialog';
import { PriorityFilterDropdown } from '@vibe/ui/components/PriorityFilterDropdown';
import {
  MultiSelectDropdown,
  type MultiSelectDropdownOption,
} from '@vibe/ui/components/MultiSelectDropdown';
import {
  PropertyDropdown,
  type PropertyDropdownOption,
} from '@vibe/ui/components/PropertyDropdown';

const SORT_OPTIONS: PropertyDropdownOption<KanbanSortField>[] = [
  { value: 'sort_order', label: 'Manual' },
  { value: 'priority', label: 'Priority' },
  { value: 'created_at', label: 'Created' },
  { value: 'updated_at', label: 'Updated' },
  { value: 'title', label: 'Title' },
];

interface KanbanFiltersDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  projectId: string;
  currentUserId: string | null;
  tags: Tag[];
  statuses: ProjectStatus[];
  milestones: ProjectMilestone[];
  users: OrganizationMemberWithProfile[];
  filters: KanbanFilterState;
  showSubIssues: boolean;
  showWorkspaces: boolean;
  onPrioritiesChange: (priorities: IssuePriority[]) => void;
  onAdvancedFilterChange: (next: AdvancedFilter | null) => void;
  onAssigneesChange: (assigneeIds: string[]) => void;
  onTagsChange: (tagIds: string[]) => void;
  onMilestonesChange: (milestoneIds: string[]) => void;
  onOverdueChange: (overdue: boolean) => void;
  onSortChange: (
    sortField: KanbanSortField,
    sortDirection: 'asc' | 'desc'
  ) => void;
  onShowSubIssuesChange: (show: boolean) => void;
  onShowWorkspacesChange: (show: boolean) => void;
  hideBlocked: boolean;
  onHideBlockedChange: (hide: boolean) => void;
  hasActiveFilters: boolean;
  onClearFilters: () => void;
}

export function KanbanFiltersDialog({
  open,
  onOpenChange,
  projectId,
  currentUserId,
  tags,
  statuses,
  milestones,
  users,
  filters,
  showSubIssues,
  showWorkspaces,
  onPrioritiesChange,
  onAdvancedFilterChange,
  onAssigneesChange,
  onTagsChange,
  onMilestonesChange,
  onOverdueChange,
  onSortChange,
  onShowSubIssuesChange,
  onShowWorkspacesChange,
  hideBlocked,
  onHideBlockedChange,
  hasActiveFilters,
  onClearFilters,
}: KanbanFiltersDialogProps) {
  const { t } = useTranslation('common');

  const currentUser = useMemo(
    () => users.find((user) => user.user_id === currentUserId) ?? null,
    [users, currentUserId]
  );

  const assigneeDialogOptions = useMemo(
    () => [
      {
        value: KANBAN_ASSIGNEE_FILTER_VALUES.UNASSIGNED,
        label: t('kanban.unassigned', 'Unassigned'),
        renderOption: () => (
          <div className="flex items-center gap-base">
            <UsersIcon className="size-icon-xs text-low" weight="bold" />
            {t('kanban.unassigned', 'Unassigned')}
          </div>
        ),
      },
      {
        value: KANBAN_ASSIGNEE_FILTER_VALUES.SELF,
        label: t('kanban.self', 'Me'),
        renderOption: () => (
          <div className="flex items-center gap-base">
            {currentUser ? (
              <UserAvatar user={currentUser} className="h-4 w-4 text-[8px]" />
            ) : (
              <UsersIcon className="size-icon-xs text-low" weight="bold" />
            )}
            {t('kanban.self', 'Me')}
          </div>
        ),
      },
    ],
    [t, currentUser]
  );

  const tagOptions: MultiSelectDropdownOption<string>[] = useMemo(
    () =>
      tags.map((tag) => ({
        value: tag.id,
        label: tag.name,
        renderOption: () => (
          <div className="flex items-center gap-base">
            <span
              className="h-2 w-2 shrink-0 rounded-full"
              style={{ backgroundColor: tag.color }}
            />
            {tag.name}
          </div>
        ),
      })),
    [tags]
  );

  const milestoneOptions: MultiSelectDropdownOption<string>[] = useMemo(
    () => [
      {
        value: KANBAN_MILESTONE_FILTER_VALUES.NONE,
        label: t('kanban.noMilestone', 'No milestone'),
      },
      ...milestones.map((milestone) => ({
        value: milestone.id,
        label: milestone.name,
      })),
    ],
    [milestones, t]
  );

  const usersById = useMemo(() => {
    const map = new Map<string, OrganizationMemberWithProfile>();
    for (const user of users) {
      map.set(user.user_id, user);
    }
    return map;
  }, [users]);

  const renderAssigneeBadge = useMemo(
    () => (selectedIds: string[]) => {
      const resolved = selectedIds
        .filter((id) => id !== KANBAN_ASSIGNEE_FILTER_VALUES.UNASSIGNED)
        .map((id) => {
          if (id === KANBAN_ASSIGNEE_FILTER_VALUES.SELF) {
            return currentUser;
          }

          return usersById.get(id);
        })
        .filter((member): member is OrganizationMemberWithProfile => !!member);

      if (resolved.length === 0) {
        return (
          <Badge
            variant="secondary"
            className="h-5 min-w-5 justify-center border-none bg-brand px-1.5 py-0 text-xs"
          >
            {selectedIds.length}
          </Badge>
        );
      }

      return <KanbanAssignee assignees={resolved} />;
    },
    [currentUser, usersById]
  );

  const handleOpenAssigneeDialog = useCallback(() => {
    void AssigneeSelectionDialog.show({
      projectId,
      issueIds: [],
      isCreateMode: true,
      createModeAssigneeIds: filters.assigneeIds,
      onCreateModeAssigneesChange: onAssigneesChange,
      additionalOptions: assigneeDialogOptions,
    });
  }, [
    assigneeDialogOptions,
    filters.assigneeIds,
    onAssigneesChange,
    projectId,
  ]);

  const toggleSortDirection = useCallback(() => {
    onSortChange(
      filters.sortField,
      filters.sortDirection === 'asc' ? 'desc' : 'asc'
    );
  }, [filters.sortDirection, filters.sortField, onSortChange]);

  // Advanced mode is derived from the presence of a filter tree. Switching on
  // seeds the tree from the current flat filters (loss-lessly), so the same
  // result set carries over; switching off drops the tree back to null.
  const isAdvanced = filters.advancedFilter != null;
  const handleModeChange = useCallback(
    (advanced: boolean) => {
      if (advanced === (filters.advancedFilter != null)) return;
      onAdvancedFilterChange(
        advanced ? buildTreeFromSimpleFilters(filters) : null
      );
    },
    [filters, onAdvancedFilterChange]
  );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className="p-0"
        // Radix would focus the first control, the "Simple" mode switch, and
        // Return would then discard an advanced filter. There is no confirm
        // here (filters apply live), so start on the dialog itself.
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          (event.currentTarget as HTMLElement).focus();
        }}
      >
        <div className="border-b border-border px-double pb-base pt-double">
          <DialogHeader className="space-y-half">
            <DialogTitle>{t('kanban.filters', 'Filters')}</DialogTitle>
            <DialogDescription>
              {t(
                'kanban.filtersDescription',
                'Adjust filters and sorting for this board view.'
              )}
            </DialogDescription>
          </DialogHeader>
        </div>

        <div className="max-h-[72vh] space-y-double overflow-y-auto px-double py-double">
          <div className="flex items-center gap-half">
            <div className="inline-flex rounded-sm bg-panel p-[2px]">
              <button
                type="button"
                onClick={() => handleModeChange(false)}
                className={cn(
                  'rounded-[4px] px-base py-half text-sm transition-colors',
                  !isAdvanced
                    ? 'bg-secondary text-normal'
                    : 'text-low hover:text-normal'
                )}
              >
                {t('kanban.filterModeSimple', 'Simple')}
              </button>
              <button
                type="button"
                onClick={() => handleModeChange(true)}
                className={cn(
                  'rounded-[4px] px-base py-half text-sm transition-colors',
                  isAdvanced
                    ? 'bg-secondary text-normal'
                    : 'text-low hover:text-normal'
                )}
              >
                {t('kanban.filterModeAdvanced', 'Advanced')}
              </button>
            </div>
          </div>

          {isAdvanced ? (
            <FilterTreeEditor
              value={filters.advancedFilter as AdvancedFilter}
              onChange={onAdvancedFilterChange}
              statuses={statuses}
              tags={tags}
              milestones={milestones}
              users={users}
            />
          ) : (
            <div className="flex flex-wrap items-center gap-base">
              <PriorityFilterDropdown
                values={filters.priorities}
                onChange={onPrioritiesChange}
              />

              <button
                type="button"
                onClick={handleOpenAssigneeDialog}
                className={cn(
                  'flex items-center gap-half rounded-sm bg-panel px-base py-half',
                  'text-sm text-normal transition-colors hover:bg-secondary'
                )}
              >
                <UsersIcon className="size-icon-xs" weight="bold" />
                <span>{t('kanban.assignee', 'Assignee')}</span>
                {filters.assigneeIds.length > 0 &&
                  renderAssigneeBadge(filters.assigneeIds)}
              </button>

              {tags.length > 0 && (
                <MultiSelectDropdown
                  values={filters.tagIds}
                  options={tagOptions}
                  onChange={onTagsChange}
                  icon={TagIcon}
                  label={t('kanban.tags', 'Tags')}
                  menuLabel={t('kanban.filterByTag', 'Filter by tag')}
                />
              )}

              <MultiSelectDropdown
                values={filters.milestoneIds ?? []}
                options={milestoneOptions}
                onChange={onMilestonesChange}
                icon={FlagIcon}
                label={t('kanban.milestones', 'Milestones')}
                menuLabel={t('kanban.filterByMilestone', 'Filter by milestone')}
              />

              <div className="flex items-center gap-half rounded-sm bg-panel px-base py-half">
                <span className="whitespace-nowrap text-sm text-normal">
                  {t('kanban.overdueFilterLabel', 'Overdue')}
                </span>
                <Switch
                  checked={filters.overdue ?? false}
                  onCheckedChange={onOverdueChange}
                />
              </div>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-base">
            <PropertyDropdown
              value={filters.sortField}
              options={SORT_OPTIONS}
              onChange={(field) => onSortChange(field, filters.sortDirection)}
              icon={
                filters.sortDirection === 'asc'
                  ? SortAscendingIcon
                  : SortDescendingIcon
              }
              label={t('kanban.sortBy', 'Sort')}
            />

            <button
              type="button"
              onClick={toggleSortDirection}
              className={cn(
                'flex items-center justify-center rounded-sm p-half',
                'text-normal transition-colors hover:bg-secondary'
              )}
              title={
                filters.sortDirection === 'asc'
                  ? t('kanban.sortAscending', 'Ascending')
                  : t('kanban.sortDescending', 'Descending')
              }
            >
              {filters.sortDirection === 'asc' ? (
                <SortAscendingIcon className="size-icon-base" />
              ) : (
                <SortDescendingIcon className="size-icon-base" />
              )}
            </button>

            <div className="flex items-center gap-half rounded-sm bg-panel px-base py-half">
              <span className="whitespace-nowrap text-sm text-normal">
                {t('kanban.subIssuesFilterLabel', 'Sub-issues')}
              </span>
              <Switch
                checked={showSubIssues}
                onCheckedChange={onShowSubIssuesChange}
              />
            </div>

            <div className="flex items-center gap-half rounded-sm bg-panel px-base py-half">
              <span className="whitespace-nowrap text-sm text-normal">
                {t('kanban.workspacesFilterLabel', 'Workspaces')}
              </span>
              <Switch
                checked={showWorkspaces}
                onCheckedChange={onShowWorkspacesChange}
              />
            </div>

            <div className="flex items-center gap-half rounded-sm bg-panel px-base py-half">
              <span className="whitespace-nowrap text-sm text-normal">
                {t('kanban.hideBlockedFilterLabel', 'Hide blocked')}
              </span>
              <Switch
                checked={hideBlocked}
                onCheckedChange={onHideBlockedChange}
              />
            </div>
          </div>
        </div>

        <div className="flex items-center justify-end border-t border-border px-double py-base">
          <PrimaryButton
            variant="tertiary"
            value={t('kanban.clearFilters', 'Clear filters')}
            actionIcon={XIcon}
            onClick={onClearFilters}
            disabled={!hasActiveFilters}
          />
        </div>
      </DialogContent>
    </Dialog>
  );
}
