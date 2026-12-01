import { createHash } from 'node:crypto';
import {
  githubIssueRepository,
  githubIssueLinkKey,
} from './github-sub-issues.mjs';

// An explicit allowlist, never an organization-wide search or credential change.
export function githubReviewRepositories(config) {
  const configured = config.reviewRepositories;
  if (configured !== undefined && !Array.isArray(configured)) {
    throw new Error('reviewRepositories must be an array of owner/repo names');
  }
  const repositories = configured?.length
    ? configured
    : config.owner && config.repo
      ? [`${config.owner}/${config.repo}`]
      : [];
  return [
    ...new Set(
      repositories.map((repository) => {
        if (
          typeof repository !== 'string' ||
          !/^[a-z0-9_-]+\/[a-z0-9_.-]+$/i.test(repository.trim()) ||
          ['.', '..'].includes(repository.trim().split('/')[1])
        ) {
          throw new Error(
            'Each review repository must be an explicit owner/repo name'
          );
        }
        return repository.trim().toLowerCase();
      })
    ),
  ];
}

// `reviewProjectMap`: `owner/repo` or `owner/*` → Vibe project id for that
// repository's review issues. Unmapped repositories use the destination's
// own project. An exact repository beats its owner pattern.
export function githubReviewProjectMap(config) {
  const map = config.reviewProjectMap;
  if (map === undefined || map === null) return {};
  if (typeof map !== 'object' || Array.isArray(map))
    throw new Error('reviewProjectMap must map owner/repo or owner/* to a project id');
  const normalized = {};
  for (const [key, projectId] of Object.entries(map)) {
    const name = key.trim().toLowerCase();
    if (
      !/^[a-z0-9_-]+\/(?:\*|[a-z0-9_.-]+)$/.test(name) ||
      ['.', '..'].includes(name.split('/')[1]) ||
      typeof projectId !== 'string' ||
      !/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(projectId.trim())
    )
      throw new Error(
        `reviewProjectMap entry ${key} must map owner/repo or owner/* to a project id`
      );
    normalized[name] = projectId.trim().toLowerCase();
  }
  return normalized;
}

export function githubReviewProjectId(config, repository) {
  const map = githubReviewProjectMap(config);
  const name = String(repository).toLowerCase();
  return map[name] || map[`${name.split('/')[0]}/*`] || null;
}

export async function searchGithubPrs({
  fetchImpl,
  apiBase,
  headers,
  repository,
  qualifier,
  perPage,
  reviewLogin,
  dateRange,
  onPr,
}) {
  const prs = new Map();
  const scope = repository ? `repo:${repository} ` : '';
  const date = (seconds) => new Date(seconds * 1000).toISOString();
  const range = dateRange
    ? ` ${dateRange.field}:${date(dateRange.start)}..${date(dateRange.end)}`
    : '';
  const searchScope = repository || 'related PRs';
  for (let page = 1; ; page += 1) {
    const params = new URLSearchParams({
      q: `${scope}is:pr ${qualifier}${range}`,
      per_page: String(perPage),
      page: String(page),
      sort: 'updated',
      order: 'desc',
    });
    const response = await fetchImpl(`${apiBase}/search/issues?${params}`, {
      headers,
    });
    if (!response.ok)
      throw new Error(
        `GitHub PR search failed for ${searchScope}: ${response.status}`
      );
    const body = await response.json();
    // GitHub search cannot page beyond 1000. Never publish a partial snapshot
    // as a successful reconciliation (including a timed-out search response).
    if (
      body.incomplete_results ||
      body.total_count > 1000 ||
      !Array.isArray(body.items)
    ) {
      if (reviewLogin)
        return listGithubReviewPrs({
          fetchImpl,
          apiBase,
          headers,
          repository,
          reviewLogin,
        });
      if (
        body.total_count > 1000 &&
        dateRange &&
        dateRange.start < dateRange.end
      ) {
        const { start, end, field } = dateRange;
        const middle = Math.floor((start + end) / 2);
        const options = {
          fetchImpl, apiBase, headers, repository, qualifier, perPage, onPr,
        };
        let failure;
        for (const [from, to] of [[start, middle], [middle + 1, end]]) {
          try {
            const found = await searchGithubPrs({
              ...options,
              dateRange: { field, start: from, end: to },
            });
            for (const pr of found) prs.set(githubIssueLinkKey(pr), pr);
          } catch (error) {
            failure ??= error;
          }
        }
        if (failure) throw failure;
        return [...prs.values()];
      }
      throw new Error(`Incomplete GitHub PR search for ${searchScope}`);
    }
    for (const item of body.items) {
      const source = githubIssueRepository(item)?.toLowerCase();
      if (
        !source ||
        !/^[a-z0-9_-]+\/[a-z0-9_.-]+$/.test(source) ||
        ['.', '..'].includes(source.split('/')[1]) ||
        !Number.isSafeInteger(item.number) ||
        item.number < 1 ||
        (repository && source !== repository.toLowerCase())
      ) {
        throw new Error(
          `GitHub PR search returned an unexpected repository or PR number for ${searchScope}`
        );
      }
      const pr = { ...item, repository: source };
      prs.set(githubIssueLinkKey(pr), pr);
      onPr?.(pr);
    }
    if (body.items.length < perPage || page * perPage >= body.total_count) {
      if ((!repository || qualifier.includes('review-requested:')) && prs.size !== body.total_count)
        throw new Error(`Incomplete GitHub PR search for ${searchScope}`);
      break;
    }
    if (page * perPage >= 1000)
      throw new Error(`GitHub PR search pagination limit for ${searchScope}`);
  }
  return [...prs.values()];
}

// Search is capped and can time out. The same repository's open-PR endpoint
// supplies direct requested_reviewers without a search-index limit.
async function listGithubReviewPrs({
  fetchImpl,
  apiBase,
  headers,
  repository,
  reviewLogin,
}) {
  const prs = new Map();
  for (let page = 1; ; page += 1) {
    const params = new URLSearchParams({
      state: 'open',
      per_page: '100',
      page: String(page),
    });
    const response = await fetchImpl(
      `${apiBase}/repos/${repository}/pulls?${params}`,
      { headers }
    );
    if (!response.ok)
      throw new Error(
        `GitHub review PR list failed for ${repository}: ${response.status}`
      );
    const items = await response.json();
    if (!Array.isArray(items))
      throw new Error(`Invalid GitHub review PR list for ${repository}`);
    for (const item of items) {
      const source = String(item.base?.repo?.full_name || '').toLowerCase();
      if (source !== repository.toLowerCase())
        throw new Error(
          `GitHub PR list returned an unexpected repository for ${repository}`
        );
      if (
        item.draft ||
        !(item.requested_reviewers || []).some(
          (reviewer) =>
            String(reviewer.login).toLowerCase() === reviewLogin.toLowerCase()
        )
      )
        continue;
      const pr = { ...item, repository: source };
      prs.set(githubIssueLinkKey(pr), pr);
    }
    if (items.length < 100) break;
  }
  return [...prs.values()];
}

// The API accepts a client UUID. A lost response or server restart can then be
// recovered by GET, without a separate non-atomic action receipt.
export function githubReviewIssueId(projectId, url) {
  const bytes = createHash('sha256')
    .update(`${projectId}:${url.toLowerCase()}`)
    .digest()
    .subarray(0, 16);
  bytes[6] = (bytes[6] & 0x0f) | 0x80;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString('hex');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function githubReviewRuleVersion(rule) {
  return createHash('sha256')
    .update(JSON.stringify([rule.script, rule.config || {}]))
    .digest('hex');
}

// Independent of issue cursors/seed/seenIds: old, newly requested reviews and
// previously seeded misses are reconciled against actual PR→issue links.
// `loadPrs` is GitHub's "Awaiting review from you" (`review-requested:`) list.
// A tracked PR that left it (review submitted, request removed, closed) and
// comes back is awaiting this account again: `pr_review_requested`.
// `stillAwaiting` confirms a departure on the PR itself, so a one-poll search
// miss or the direct-only fallback list cannot start a review round.
export async function reconcileGithubReviewPrs({
  config,
  repositories,
  loadPrs,
  loadHead,
  findTracking,
  pendingRetry,
  emit,
  persist,
  stillAwaiting = async () => false,
  now = () => new Date().toISOString(),
}) {
  const rows = [];
  const errors = [];
  let processed = 0;
  const heads = (config.reviewPrHeads ||= {});
  for (const repository of repositories) {
    try {
      const prs = await loadPrs(repository);
      const awaiting = new Set(prs.map(githubIssueLinkKey));
      for (const [key, row] of Object.entries(heads)) {
        if (
          !key.startsWith(`${repository}#`) ||
          awaiting.has(key) ||
          row.awaiting === false
        )
          continue;
        // Pre-upgrade rows (no flag) were not seen awaiting: nothing to confirm.
        if (row.awaiting === true) {
          const number = Number(key.slice(repository.length + 1));
          try {
            if (await stillAwaiting({ repository, number })) continue;
          } catch {
            continue; // unconfirmed: ask again next poll
          }
        }
        // When it left identifies the round its return re-requests.
        row.awaiting = false;
        row.awaitingEndedAt = now();
      }
      for (const pr of prs) {
        try {
          const key = githubIssueLinkKey(pr);
          const head = await loadHead(pr);
          const previous = heads[key];
          const previousHeadSha = previous?.headSha || null;
          let tracking = await findTracking(pr, head);
          const retry = pendingRetry(pr);
          if ((!tracking || tracking.needsDelivery) && !retry) {
            await emit({ ...pr, ...head, type: 'pr' });
            processed += 1;
            tracking = await findTracking(pr, head);
          }
          if (tracking && previousHeadSha && previousHeadSha !== head.headSha) {
            await emit({ ...pr, ...head, type: 'pr_updated', previousHeadSha });
          }
          if (tracking && previous?.awaiting === false) {
            await emit({
              ...pr,
              ...head,
              type: 'pr_review_requested',
              issueId: tracking.issueId,
              previousHeadSha,
              awaitingEndedAt: previous.awaitingEndedAt || null,
            });
          }
          heads[key] = { ...head, awaiting: true };
          for (const target of tracking?.targets || []) {
            if (target.error)
              errors.push({
                repository,
                number: pr.number,
                connectorId: target.connectorId,
                ruleId: target.ruleId,
                error: target.error,
              });
          }
          rows.push({
            repository,
            number: pr.number,
            url: pr.html_url,
            ...head,
            issueId: tracking?.issueId || null,
            targets: tracking?.targets || [],
            status: tracking?.linked
              ? 'tracked'
              : pendingRetry(pr) || (tracking ? 'link_pending' : 'untracked'),
          });
          await persist();
        } catch (error) {
          errors.push({
            repository,
            number: pr.number,
            error: String(error.message || error),
          });
          rows.push({
            repository,
            number: pr.number,
            url: pr.html_url,
            headSha: null,
            issueId: null,
            status: 'error',
            error: String(error.message || error),
          });
        }
      }
    } catch (error) {
      errors.push({ repository, error: String(error.message || error) });
    }
  }
  const snapshot = {
    checkedAt: new Date().toISOString(),
    repositories,
    complete: errors.length === 0,
    open: rows,
    missing: rows.filter((row) => row.status !== 'tracked'),
    errors,
  };
  config.reviewPrReconciliation = snapshot;
  await persist();
  return { processed, ...snapshot };
}
