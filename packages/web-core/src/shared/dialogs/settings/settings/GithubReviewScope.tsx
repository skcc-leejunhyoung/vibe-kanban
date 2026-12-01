import { useTranslation } from 'react-i18next';
import { PrimaryButton } from '@vibe/ui/components/PrimaryButton';
import type { AutomationConnector } from '@/shared/lib/automationWorker';
import { SettingsField, SettingsSelect } from './SettingsComponents';

export function normalizeReviewProjectMap(
  raw: unknown
): Record<string, string> {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {};
  return Object.fromEntries(
    Object.entries(raw).map(([key, id]) => [
      key.trim().toLowerCase(),
      String(id),
    ])
  );
}

// Mirrors the worker's `reviewProjectMap`: an exact repository beats its
// `owner/*` pattern.
export function githubReviewProjectId(
  map: Record<string, string>,
  repository: string
): string | undefined {
  const name = repository.toLowerCase();
  return map[name] ?? map[`${name.split('/')[0]}/*`];
}

// One `owner/*` row per owner, followed by that owner's repositories.
export function githubReviewProjectRows(repositories: string[]): string[] {
  const names = [...new Set(repositories.map((repo) => repo.toLowerCase()))];
  const owners = [...new Set(names.map((repo) => repo.split('/')[0]))];
  return owners.flatMap((owner) => [
    `${owner}/*`,
    ...names.filter((repo) => repo.startsWith(`${owner}/`)),
  ]);
}

export function GithubReviewProjectFields({
  repositories,
  value,
  projects,
  onChange,
}: {
  repositories: string[];
  value: Record<string, string>;
  projects: { id: string; name: string }[];
  onChange: (value: Record<string, string>) => void;
}) {
  const { t } = useTranslation('settings');
  const rows = githubReviewProjectRows(repositories);
  if (!rows.length) return null;
  const options = [
    {
      value: '',
      label: t(
        'settings.automation.reviewProjectDefault',
        'Default destination project'
      ),
    },
    ...projects.map((project) => ({ value: project.id, label: project.name })),
    // Keep a mapped project visible even if it is not listed for this account.
    ...[...new Set(Object.values(value))]
      .filter((id) => !projects.some((project) => project.id === id))
      .map((id) => ({ value: id, label: id })),
  ];
  return (
    <SettingsField
      label={t(
        'settings.automation.reviewProjects',
        'Review issue project per repository'
      )}
      description={t(
        'settings.automation.reviewProjectsHelp',
        'A repository uses its own choice, else its owner/* choice, else the default destination project.'
      )}
    >
      <div className="space-y-2">
        {rows.map((row) => (
          <div
            key={row}
            className="grid grid-cols-1 items-center gap-2 sm:grid-cols-2"
          >
            <span className="text-sm text-normal">{row}</span>
            <SettingsSelect
              value={value[row] ?? ''}
              options={options}
              onChange={(projectId) => {
                const next = { ...value };
                if (projectId) next[row] = projectId;
                else delete next[row];
                onChange(next);
              }}
            />
          </div>
        ))}
      </div>
    </SettingsField>
  );
}

export function GithubReviewScope({
  connector: c,
  workerEnabled,
  busy,
  onEdit,
  projectNames = {},
}: {
  connector: AutomationConnector;
  workerEnabled: boolean;
  busy: boolean;
  onEdit: (connector: AutomationConnector) => void;
  projectNames?: Record<string, string>;
}) {
  const { t } = useTranslation('settings');
  const configured = Array.isArray(c.config.reviewRepositories)
    ? c.config.reviewRepositories.map(String)
    : [];
  const projectMap = normalizeReviewProjectMap(c.config.reviewProjectMap);
  const repositories = (
    configured.length ? configured : [`${c.config.owner}/${c.config.repo}`]
  ).map((repo) => {
    const projectId = githubReviewProjectId(projectMap, repo);
    return projectId
      ? `${repo} → ${projectNames[projectId] ?? projectId}`
      : repo;
  });
  const reconciliation = c.config.reviewPrReconciliation as
    | {
        checkedAt: string;
        complete: boolean;
        open: Array<{
          repository: string;
          number: number;
          headSha: string | null;
          targets?: Array<{
            ruleId: string;
            connectorId: string;
            projectId: string;
            issueId: string;
            ready: boolean;
            error?: string;
          }>;
        }>;
        missing: Array<{
          repository: string;
          number: number;
          status: string;
        }>;
        errors: Array<{
          repository: string;
          number?: number;
          connectorId?: string;
          ruleId?: string;
          error: string;
        }>;
      }
    | undefined;
  return (
    <div className="space-y-2 rounded-sm border border-border p-3 text-sm">
      <div className="font-medium text-normal">{c.name}</div>
      <p>
        {t(
          'settings.automation.reviewScope',
          'Review requests monitored: {{repositories}}',
          {
            repositories:
              workerEnabled && c.enabled && c.config.reviewPrs
                ? repositories.join(', ')
                : t('settings.automation.reviewScopeNone', 'None (disabled)'),
          }
        )}
      </p>
      {workerEnabled &&
        c.enabled &&
        c.config.notifyPrComments !== false &&
        configured.length === 0 && (
          <p>
            {t(
              'settings.automation.prActivityAutomaticScope',
              'PR activity notifications automatically follow pull requests related to the connected GitHub account.'
            )}
          </p>
        )}
      <p className="text-low">
        {t(
          'settings.automation.reviewScopeWarning',
          'Repositories outside this list are not monitored for review requests. Assigned issue filters apply only to the primary repository. Add a repository below using the existing credential; no organization-wide access is requested.'
        )}
      </p>
      <PrimaryButton
        variant="secondary"
        value={t(
          'settings.automation.editReviewScope',
          'Edit monitored repositories'
        )}
        onClick={() => onEdit(c)}
        disabled={busy}
      />
      {Array.isArray(c.config.prCommentErrors) &&
        c.config.prCommentErrors.map(
          (error: { repository: string; number?: number; error: string }) => (
            <p
              className="text-warning"
              key={`activity:${error.repository}:${error.number}`}
            >
              {error.repository}
              {error.number ? `#${error.number}` : ''}: {error.error}
            </p>
          )
        )}
      {reconciliation && (
        <div className="space-y-1 text-low">
          <p>
            {t(
              'settings.automation.reviewReconciliation',
              'Last review check: {{checkedAt}} · Open: {{open}} · Untracked or unlinked: {{missing}} · Complete: {{complete}}',
              {
                checkedAt: reconciliation.checkedAt,
                open: reconciliation.open.length,
                missing: reconciliation.missing.length,
                complete: String(reconciliation.complete),
              }
            )}
          </p>
          {reconciliation.open.map((pr) => (
            <p key={`${pr.repository}#${pr.number}`}>
              {pr.repository}#{pr.number} · {pr.headSha?.slice(0, 12) || '—'}
            </p>
          ))}
          {reconciliation.open.flatMap((pr) =>
            (pr.targets || [])
              .filter((target) => target.error)
              .map((target) => (
                <p
                  className="text-warning"
                  key={`${pr.repository}#${pr.number}:${target.ruleId}:${target.connectorId}:${target.projectId}`}
                >
                  {pr.repository}#{pr.number} · {target.connectorId}:{' '}
                  {target.error}
                </p>
              ))
          )}
          {reconciliation.missing.map((pr) => (
            <p className="text-warning" key={`${pr.repository}#${pr.number}`}>
              {pr.repository}#{pr.number} · {pr.status}
            </p>
          ))}
          {reconciliation.errors.map((error) => (
            <p
              className="text-warning"
              key={`${error.repository}:${error.number}:${error.connectorId}:${error.ruleId}`}
            >
              {error.repository}: {error.error}
            </p>
          ))}
        </div>
      )}
    </div>
  );
}
